//! Exploration fallback for click targets the deterministic path cannot resolve.
//!
//! Only reached after the gate rejects a click target with `GATE_NO_TARGET` or
//! `GATE_LOW_CONFIDENCE`. Plain http(s) links are grouped by destination, ranked
//! with a cheap lexical prior, and the top K destinations are read in background
//! tabs. A pluggable [`PageDecider`] picks one destination or refuses. The chosen
//! link is then clicked through the normal gate and execute path.

use crate::contracts::{CandidateSet, Element, Question};
use crate::decision::{criterion_name_tokens, exact_name_matches, link_destination_key};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use url::Url;

pub const MAX_K: usize = 4;

/// Words that carry no destination meaning in navigation instructions.
const STOPWORDS: &[&str] = &[
    "a", "about", "an", "and", "are", "as", "at", "be", "by", "can", "click", "do", "for", "from",
    "go", "goto", "has", "have", "how", "i", "in", "into", "is", "it", "its", "link", "me", "my",
    "navigate", "of", "on", "open", "or", "page", "please", "show", "that", "the", "their", "them",
    "there", "this", "to", "visit", "want", "what", "where", "which", "who", "with", "www", "http",
    "https", "html", "htm", "index", "php", "aspx",
];

/// Name or URL words that suggest an action with side effects.
const SIDE_EFFECT_WORDS: &[&str] = &[
    "logout",
    "signout",
    "logoff",
    "delete",
    "remove",
    "unsubscribe",
    "deactivate",
    "destroy",
    "revoke",
    "terminate",
    "purchase",
    "checkout",
];
const SIDE_EFFECT_PHRASES: &[&str] = &[
    "log out",
    "sign out",
    "log off",
    "cancel subscription",
    "close account",
    "buy now",
];
const DOWNLOAD_EXTENSIONS: &[&str] = &[
    "zip", "exe", "dmg", "pkg", "msi", "tar", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar", "whl",
    "deb", "rpm", "apk", "appimage", "iso", "img", "jar", "msix", "nupkg", "bin",
];

fn stem(token: &str) -> String {
    let t = token;
    if t.len() > 4 && t.ends_with("ies") {
        return format!("{}y", &t[..t.len() - 3]);
    }
    if t.len() > 3 && t.ends_with('s') && !t.ends_with("ss") && !t.ends_with("us") {
        return t[..t.len() - 1].to_owned();
    }
    t.to_owned()
}

/// Lowercased, stemmed content tokens without stopwords, in order.
pub fn content_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !STOPWORDS.contains(t))
        .map(stem)
        .collect()
}

/// 1.0 for an equal stem, 0.6 when one stem (at least 3 characters) prefixes the other.
fn token_match(query: &str, token: &str) -> f64 {
    if query == token {
        return 1.0;
    }
    let (short, long) = if query.len() <= token.len() {
        (query, token)
    } else {
        (token, query)
    };
    if short.len() >= 3 && long.starts_with(short) {
        0.6
    } else {
        0.0
    }
}

fn best_match(query: &str, tokens: &[String]) -> f64 {
    tokens
        .iter()
        .map(|t| token_match(query, t))
        .fold(0.0, f64::max)
}

fn path_tokens(raw: &str) -> Vec<String> {
    Url::parse(raw)
        .map(|u| {
            let mut s = u.path().to_owned();
            if let Some(q) = u.query() {
                s.push(' ');
                s.push_str(q);
            }
            content_tokens(&s)
        })
        .unwrap_or_default()
}

fn without_fragment(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    url.set_fragment(None);
    Some(url.to_string())
}

/// True for links whose name or URL suggests a side effect or a file download,
/// and for non-http(s) schemes (mailto:, tel:, javascript:, ...).
pub fn side_effect(name: &str, raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url.trim()) else {
        return true;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return true;
    }
    let lname = name.to_lowercase();
    let lurl = format!("{}?{}", url.path(), url.query().unwrap_or("")).to_lowercase();
    let words: Vec<&str> = lname
        .split(|c: char| !c.is_alphanumeric())
        .chain(lurl.split(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    if words.iter().any(|w| SIDE_EFFECT_WORDS.contains(w)) {
        return true;
    }
    let spaced = |s: &str| s.replace(['-', '_', '/', '.'], " ");
    if SIDE_EFFECT_PHRASES
        .iter()
        .any(|p| spaced(&lname).contains(p) || spaced(&lurl).contains(p))
    {
        return true;
    }
    let last = url.path().rsplit('/').next().unwrap_or("").to_lowercase();
    if let Some((_, ext)) = last.rsplit_once('.')
        && DOWNLOAD_EXTENSIONS.contains(&ext)
    {
        return true;
    }
    false
}

/// One destination: every plain link to the same normalised URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PoolEntry {
    pub destination: String,
    pub element_ids: Vec<String>,
    pub names: Vec<String>,
    pub prior: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Pool {
    /// Ranked destinations with a positive prior (all of them, for the artifact).
    pub ranked: Vec<PoolEntry>,
    /// Instruction content tokens with their IDF over this page's link destinations.
    /// Terms shared by many links (often the site's own name) weigh little.
    pub weights: BTreeMap<String, f64>,
    pub plain_links: usize,
    pub excluded_side_effect: usize,
    pub excluded_same_page: usize,
}

/// Group plain http(s) links by destination and rank them against the instruction.
pub fn build_pool(set: &CandidateSet, instruction: &str) -> Pool {
    let query: Vec<String> = {
        let mut seen = HashSet::new();
        content_tokens(instruction)
            .into_iter()
            .filter(|t| seen.insert(t.clone()))
            .collect()
    };
    let current = without_fragment(&set.document.url);
    let mut pool = Pool::default();
    let mut groups: Vec<(String, Vec<&Element>)> = Vec::new();
    for element in set.candidates.iter().filter(|e| e.role == "link") {
        let Some(url) = element.url.as_deref() else {
            continue;
        };
        if side_effect(&element.name, url) {
            pool.excluded_side_effect += 1;
            continue;
        }
        let Some(key) = link_destination_key(url) else {
            continue;
        };
        pool.plain_links += 1;
        if current.is_some() && without_fragment(&key) == current {
            pool.excluded_same_page += 1;
            continue;
        }
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, members)) => members.push(element),
            None => groups.push((key, vec![element])),
        }
    }
    // Field tokens per destination: name (weight 3), URL path (2), context (1).
    let fields: Vec<[(f64, Vec<String>); 3]> = groups
        .iter()
        .map(|(key, members)| {
            let names = members
                .iter()
                .flat_map(|e| content_tokens(&format!("{} {}", e.name, e.description)))
                .collect();
            let context = members
                .iter()
                .flat_map(|e| content_tokens(&e.context.join(" ")))
                .collect();
            [(3.0, names), (2.0, path_tokens(key)), (1.0, context)]
        })
        .collect();
    let n = groups.len() as f64;
    let idf: BTreeMap<&str, f64> = query
        .iter()
        .map(|q| {
            let df = fields
                .iter()
                .filter(|f| f.iter().any(|(_, toks)| best_match(q, toks) > 0.0))
                .count() as f64;
            (q.as_str(), (1.0 + n / (1.0 + df)).ln())
        })
        .collect();
    let mut ranked: Vec<PoolEntry> = groups
        .iter()
        .zip(&fields)
        .map(|((key, members), f)| {
            let prior = query
                .iter()
                .map(|q| {
                    f.iter()
                        .map(|(w, toks)| w * best_match(q, toks))
                        .fold(0.0, f64::max)
                        * idf[q.as_str()]
                })
                .sum();
            let mut names: Vec<String> = members.iter().map(|e| e.name.clone()).collect();
            names.dedup();
            PoolEntry {
                destination: key.clone(),
                element_ids: members.iter().map(|e| e.id.clone()).collect(),
                names,
                prior,
            }
        })
        .filter(|entry| entry.prior > 0.0)
        .collect();
    // Stable sort keeps document order among equal priors.
    ranked.sort_by(|a, b| b.prior.total_cmp(&a.prior));
    pool.ranked = ranked;
    pool.weights = idf.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    pool
}

/// Why exploration must not run even though the gate rejected the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Block {
    /// The instruction quotes a literal target; exploring could click something else.
    QuotedLiteral,
    /// Some name in the instruction exactly matches two or more elements that are not
    /// all plain links to one destination (a dup-diff tie). It must stay a refusal.
    ExactNameConflict,
}

pub fn blocked(question: &Question, instruction: &str, quoted_values: &[String]) -> Option<Block> {
    if !quoted_values.is_empty() {
        return Some(Block::QuotedLiteral);
    }
    let matches = exact_name_matches(question, instruction);
    let mut by_name: BTreeMap<Vec<String>, Vec<&str>> = BTreeMap::new();
    for id in &matches {
        if let Some(name) = criterion_name_tokens(question, id) {
            by_name.entry(name).or_default().push(id);
        }
    }
    let conflict = by_name.values().any(|ids| {
        if ids.len() < 2 {
            return false;
        }
        let keys: Vec<Option<String>> = ids
            .iter()
            .map(|id| {
                let label = &question.criteria.iter().find(|c| c.id == *id)?.label;
                if !label.starts_with("link ") {
                    return None;
                }
                link_destination_key(question.link_urls.get(*id)?)
            })
            .collect();
        keys.iter().any(Option::is_none) || keys.iter().any(|k| k != &keys[0])
    });
    conflict.then_some(Block::ExactNameConflict)
}

/// Untrusted page facts read from a background tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PageSummary {
    pub requested: String,
    pub url: String,
    pub title: String,
    pub h1: Vec<String>,
    pub h2: Vec<String>,
    pub meta: String,
    pub text: String,
    /// "ok", "timeout", "error" or "blocked" (rate limit or challenge page).
    pub status: String,
    pub ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PageScore {
    pub destination: String,
    pub final_url: String,
    pub status: String,
    pub page: f64,
    pub prior: f64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExploreDecision {
    pub engine: String,
    pub scores: Vec<PageScore>,
    /// Index into the explored pool entries, or a refusal code.
    pub choice: Option<usize>,
    pub refusal: Option<String>,
}

/// Replaceable page-level decision (a model can implement this).
pub trait PageDecider {
    /// `weights` maps instruction content tokens to importance (IDF); an empty map
    /// weighs every token equally.
    fn decide(
        &self,
        instruction: &str,
        weights: &BTreeMap<String, f64>,
        explored: &[PoolEntry],
        pages: &[PageSummary],
    ) -> ExploreDecision;
}

pub struct LexicalDecider {
    pub min_score: f64,
    pub min_margin: f64,
    pub min_ratio: f64,
}

impl Default for LexicalDecider {
    fn default() -> Self {
        Self {
            min_score: 0.3,
            min_margin: 0.08,
            min_ratio: 1.2,
        }
    }
}

/// Field-weighted, term-weighted coverage of the instruction by one page, in [0, 1].
pub fn page_coverage(
    instruction: &str,
    weights: &BTreeMap<String, f64>,
    page: &PageSummary,
) -> f64 {
    let mut seen = HashSet::new();
    let query: Vec<String> = content_tokens(instruction)
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .collect();
    let weight = |q: &str| weights.get(q).copied().unwrap_or(1.0);
    let total: f64 = query.iter().map(|q| weight(q)).sum();
    if total <= 0.0 {
        return 0.0;
    }
    let fields = [
        (3.0, content_tokens(&page.title)),
        (3.0, content_tokens(&page.h1.join(" "))),
        (2.0, path_tokens(&page.url)),
        (2.0, content_tokens(&page.meta)),
        (1.5, content_tokens(&page.h2.join(" "))),
        (1.0, content_tokens(&page.text)),
    ];
    let got: f64 = query
        .iter()
        .map(|q| {
            weight(q)
                * fields
                    .iter()
                    .map(|(w, toks)| w * best_match(q, toks))
                    .fold(0.0, f64::max)
        })
        .sum();
    got / (3.0 * total)
}

impl PageDecider for LexicalDecider {
    fn decide(
        &self,
        instruction: &str,
        weights: &BTreeMap<String, f64>,
        explored: &[PoolEntry],
        pages: &[PageSummary],
    ) -> ExploreDecision {
        let max_prior = explored.iter().map(|e| e.prior).fold(0.0, f64::max);
        let mut scores: Vec<PageScore> = explored
            .iter()
            .zip(pages)
            .map(|(entry, page)| {
                let prior = if max_prior > 0.0 {
                    entry.prior / max_prior
                } else {
                    0.0
                };
                let ok = page.status == "ok";
                let cov = if ok {
                    page_coverage(instruction, weights, page)
                } else {
                    0.0
                };
                PageScore {
                    destination: entry.destination.clone(),
                    final_url: page.url.clone(),
                    status: page.status.clone(),
                    page: cov,
                    prior,
                    score: if ok { 0.75 * cov + 0.25 * prior } else { 0.0 },
                }
            })
            .collect();
        let refuse = |scores: Vec<PageScore>, code: &str| ExploreDecision {
            engine: "explore-lexical-v1".into(),
            scores,
            choice: None,
            refusal: Some(code.into()),
        };
        let ok: Vec<usize> = (0..scores.len())
            .filter(|i| scores[*i].status == "ok")
            .collect();
        if ok.is_empty() {
            return refuse(scores, "EXPLORE_NONE");
        }
        // Destinations that land on the same final page are one destination.
        let final_key = |s: &PageScore| without_fragment(&s.final_url).unwrap_or_default();
        let mut best_per_final: BTreeMap<String, usize> = BTreeMap::new();
        for &i in &ok {
            let key = final_key(&scores[i]);
            match best_per_final.get(&key) {
                Some(&j) if scores[j].score >= scores[i].score => {}
                _ => {
                    best_per_final.insert(key, i);
                }
            }
        }
        let mut order: Vec<usize> = best_per_final.into_values().collect();
        order.sort_by(|a, b| scores[*b].score.total_cmp(&scores[*a].score).then(a.cmp(b)));
        let top = order[0];
        let second = order.get(1).map(|i| scores[*i].score).unwrap_or(0.0);
        let top_score = scores[top].score;
        // A page that failed to load could have been the better match: refuse if its
        // link prior was at least the winner's.
        let unknown = (0..scores.len())
            .any(|i| scores[i].status != "ok" && scores[i].prior >= scores[top].prior);
        for s in &mut scores {
            s.page = (s.page * 1000.0).round() / 1000.0;
            s.prior = (s.prior * 1000.0).round() / 1000.0;
            s.score = (s.score * 1000.0).round() / 1000.0;
        }
        if top_score < self.min_score {
            return refuse(scores, "EXPLORE_NONE");
        }
        if unknown {
            return refuse(scores, "EXPLORE_INCOMPLETE");
        }
        if top_score - second < self.min_margin || top_score < self.min_ratio * second {
            return refuse(scores, "EXPLORE_AMBIGUOUS");
        }
        ExploreDecision {
            engine: "explore-lexical-v1".into(),
            scores,
            choice: Some(top),
            refusal: None,
        }
    }
}

/// True for gate rejections of the click target that exploration may try to resolve.
pub fn triggers(gate_error: &str) -> bool {
    gate_error.starts_with("GATE_NO_TARGET: target ")
        || gate_error.starts_with("GATE_LOW_CONFIDENCE: target ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{CONTRACT_VERSION, Criterion, DocumentIdentity, Operation};

    fn link(id: &str, name: &str, url: &str, context: &[&str]) -> Element {
        Element {
            id: id.into(),
            backend_node_id: Some(1),
            role: "link".into(),
            name: name.into(),
            description: String::new(),
            value: String::new(),
            context: context.iter().map(|c| (*c).into()).collect(),
            states: Default::default(),
            attributes: Default::default(),
            fingerprint: id.into(),
            url: Some(url.into()),
        }
    }

    fn set(elements: Vec<Element>) -> CandidateSet {
        CandidateSet {
            contract: CONTRACT_VERSION.into(),
            snapshot_id: "s".into(),
            document: DocumentIdentity {
                url: "https://site.test/".into(),
                title: "Home".into(),
                context_id: "f".into(),
                revision: "r".into(),
            },
            operation: Operation::Click,
            candidates: elements,
        }
    }

    #[test]
    fn side_effect_links_are_excluded() {
        for (name, url) in [
            ("Log out", "https://site.test/account"),
            ("Account", "https://site.test/logout"),
            ("Sign out", "https://site.test/session/end"),
            ("Remove item", "https://site.test/cart?id=1"),
            ("Unsubscribe", "https://site.test/u"),
            ("Get it", "https://site.test/files/tool-1.2.tar.gz"),
            ("Installer", "https://site.test/dl/setup.exe"),
            ("Wheel", "https://site.test/pkg/x-1.0-py3-none-any.whl"),
            ("Mail us", "mailto:a@site.test"),
            ("Call", "tel:+100"),
            ("Menu", "javascript:void(0)"),
        ] {
            assert!(side_effect(name, url), "{name} {url}");
        }
        for (name, url) in [
            ("Downloads", "https://site.test/downloads/"),
            ("Security policy", "https://site.test/policies/security"),
            ("Docs", "https://site.test/docs/latest/api/"),
        ] {
            assert!(!side_effect(name, url), "{name} {url}");
        }
    }

    #[test]
    fn pool_groups_by_destination_and_drops_side_effects_and_same_page() {
        let pool = build_pool(
            &set(vec![
                link("e1", "Tutorial", "https://site.test/tutorial/", &[]),
                link("e2", "Learn", "https://site.test/tutorial/", &[]),
                link("e3", "Sign out", "https://site.test/logout", &[]),
                link("e4", "Top", "https://site.test/#top", &[]),
                link(
                    "e5",
                    "Download tutorial",
                    "https://site.test/tutorial.zip",
                    &[],
                ),
                link("e6", "Blog", "https://site.test/blog/", &[]),
            ]),
            "open the tutorial for beginners",
        );
        assert_eq!(pool.excluded_side_effect, 2);
        assert_eq!(pool.excluded_same_page, 1);
        assert_eq!(pool.ranked.len(), 1, "{pool:?}");
        assert_eq!(pool.ranked[0].element_ids, vec!["e1", "e2"]);
    }

    fn page(url: &str, title: &str, h1: &str, text: &str) -> PageSummary {
        PageSummary {
            requested: url.into(),
            url: url.into(),
            title: title.into(),
            h1: vec![h1.into()],
            text: text.into(),
            status: "ok".into(),
            ..Default::default()
        }
    }

    fn entry(dest: &str, prior: f64) -> PoolEntry {
        PoolEntry {
            destination: dest.into(),
            element_ids: vec!["e1".into()],
            names: vec![],
            prior,
        }
    }

    #[test]
    fn clear_winner_is_chosen() {
        let d = LexicalDecider::default().decide(
            "open the list of releases for macOS",
            &BTreeMap::new(),
            &[
                entry("https://s.test/mac/", 2.0),
                entry("https://s.test/win/", 1.0),
            ],
            &[
                page(
                    "https://s.test/mac/",
                    "Releases for macOS",
                    "Releases for macOS",
                    "",
                ),
                page(
                    "https://s.test/win/",
                    "Releases for Windows",
                    "Releases for Windows",
                    "",
                ),
            ],
        );
        assert_eq!(d.choice, Some(0), "{d:?}");
    }

    #[test]
    fn near_tie_refuses_as_ambiguous() {
        let d = LexicalDecider::default().decide(
            "open the release notes",
            &BTreeMap::new(),
            &[
                entry("https://s.test/a", 1.0),
                entry("https://s.test/b", 1.0),
            ],
            &[
                page("https://s.test/a", "Release notes", "Release notes", ""),
                page(
                    "https://s.test/b",
                    "Release notes archive",
                    "Release notes",
                    "",
                ),
            ],
        );
        assert_eq!(d.choice, None);
        assert_eq!(d.refusal.as_deref(), Some("EXPLORE_AMBIGUOUS"));
    }

    #[test]
    fn weak_best_refuses_as_none() {
        let d = LexicalDecider::default().decide(
            "open the quarterly earnings report",
            &BTreeMap::new(),
            &[entry("https://s.test/a", 1.0)],
            &[page("https://s.test/a", "Welcome", "Hello", "nothing here")],
        );
        assert_eq!(d.refusal.as_deref(), Some("EXPLORE_NONE"));
    }

    #[test]
    fn failed_page_with_higher_prior_makes_result_incomplete() {
        let mut failed = page("https://s.test/a", "", "", "");
        failed.status = "timeout".into();
        let d = LexicalDecider::default().decide(
            "open the security policy",
            &BTreeMap::new(),
            &[
                entry("https://s.test/a", 3.0),
                entry("https://s.test/b", 1.0),
            ],
            &[
                failed,
                page("https://s.test/b", "Security policy", "Security policy", ""),
            ],
        );
        assert_eq!(d.refusal.as_deref(), Some("EXPLORE_INCOMPLETE"));
    }

    #[test]
    fn redirects_to_one_page_are_one_destination() {
        let d = LexicalDecider::default().decide(
            "open the install guide",
            &BTreeMap::new(),
            &[
                entry("https://s.test/install", 1.0),
                entry("https://s.test/install/", 1.0),
            ],
            &[
                page("https://s.test/install/", "Install guide", "Install", ""),
                page("https://s.test/install/", "Install guide", "Install", ""),
            ],
        );
        assert_eq!(d.choice, Some(0), "{d:?}");
    }

    fn question(items: &[(&str, &str, Option<&str>)]) -> Question {
        Question {
            id: "target".into(),
            instruction: String::new(),
            criteria: items
                .iter()
                .map(|(id, label, _)| Criterion {
                    id: (*id).into(),
                    label: (*label).into(),
                })
                .collect(),
            link_urls: items
                .iter()
                .filter_map(|(id, _, u)| Some(((*id).into(), (*u)?.into())))
                .collect(),
        }
    }

    #[test]
    fn exact_name_tie_with_differing_destinations_blocks_exploration() {
        let q = question(&[
            ("e1", "link \"Docs\"", Some("https://docs.site.test/")),
            ("e2", "link \"Docs\"", Some("https://site.test/doc/")),
        ]);
        assert_eq!(
            blocked(&q, "open the docs", &[]),
            Some(Block::ExactNameConflict)
        );
        assert_eq!(
            blocked(&q, "click the \"Docs\" link", &["Docs".into()]),
            Some(Block::QuotedLiteral)
        );
        let buttons = question(&[
            ("e1", "button \"Docs\"", None),
            ("e2", "link \"Docs\"", Some("https://site.test/doc/")),
        ]);
        assert_eq!(
            blocked(&buttons, "open the docs", &[]),
            Some(Block::ExactNameConflict)
        );
    }

    #[test]
    fn same_destination_or_distinct_names_do_not_block() {
        let q = question(&[
            ("e1", "link \"Python\"", Some("https://site.test/")),
            ("e2", "link \"Python\"", Some("https://site.test/")),
            (
                "e3",
                "link \"Tutorial\"",
                Some("https://site.test/tutorial/"),
            ),
        ]);
        assert_eq!(
            blocked(&q, "open the tutorial for people new to Python", &[]),
            None
        );
    }

    #[test]
    fn only_target_gate_rejections_trigger() {
        assert!(triggers(
            "GATE_NO_TARGET: target decision returned ambiguous"
        ));
        assert!(triggers(
            "GATE_LOW_CONFIDENCE: target probability=0.1, margin=0.0"
        ));
        assert!(!triggers("GATE_INVALID_DECISION: target probabilities ..."));
        assert!(!triggers(
            "GATE_NO_TARGET: operation decision returned none"
        ));
    }
}
