use crate::contracts::{CONTRACT_VERSION, Decision, DecisionBundle, QuestionBundle};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use url::Url;

fn tokens(text: &str) -> HashSet<String> {
    text.to_ascii_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| token.len() > 1)
        .map(str::to_owned)
        .collect()
}

fn ordered_tokens(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn accessible_name(label: &str) -> Option<String> {
    let start = label.find('"')?;
    serde_json::Deserializer::from_str(&label[start..])
        .into_iter::<String>()
        .next()?
        .ok()
}

/// Conservative destination key for collapsing tied links. Only absolute http(s)
/// URLs qualify. Scheme and host are lowercased by the URL parser, an empty
/// fragment (`#`) is dropped, and path, query and any non-empty fragment are kept
/// exactly (hash-routed apps use the fragment as the destination).
pub fn link_destination_key(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if url.fragment() == Some("") {
        url.set_fragment(None);
    }
    Some(url.to_string())
}

/// True when every tied ID is a link (per `link_urls`) whose destination key is the
/// same, so clicking any of them is equivalent. Non-links, missing or empty URLs,
/// non-http(s) schemes such as `javascript:` and differing URLs never collapse.
fn same_destination(question: &crate::contracts::Question, tied: &[&str]) -> bool {
    if tied.len() < 2 {
        return false;
    }
    let mut keys = tied.iter().map(|id| {
        let label = question
            .criteria
            .iter()
            .find(|c| c.id == *id)?
            .label
            .as_str();
        label.starts_with("link ").then_some(())?;
        link_destination_key(question.link_urls.get(*id)?)
    });
    let Some(Some(first)) = keys.next() else {
        return false;
    };
    keys.all(|key| key.as_deref() == Some(first.as_str()))
}

/// Role named explicitly for the target, from instruction words outside quoted
/// literals ("click the \"Web APIs\" link" -> `link`). Several distinct role words
/// mean no hint, so the result is never a guess between roles.
pub fn role_hint(instruction: &str) -> Option<&'static str> {
    let quote = Regex::new(r#"["'][^"']+["']"#).expect("static regex");
    let unquoted = quote.replace_all(instruction, " ");
    let words = ordered_tokens(&unquoted);
    let mut roles: Vec<&'static str> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let next = words.get(index + 1).map(String::as_str);
        let previous = index.checked_sub(1).map(|i| words[i].as_str());
        let role = match word.as_str() {
            "link" | "links" | "hyperlink" => Some("link"),
            "button" | "buttons" if previous == Some("radio") => None,
            "button" | "buttons" => Some("button"),
            "radio" => Some("radio"),
            "tab" | "tabs" => Some("tab"),
            "checkbox" | "checkboxes" => Some("checkbox"),
            "box" if previous == Some("check") => Some("checkbox"),
            "menuitem" => Some("menuitem"),
            "menu" if next == Some("item") => Some("menuitem"),
            "switch" | "toggle" => Some("switch"),
            _ => None,
        };
        if let Some(role) = role
            && !roles.contains(&role)
        {
            roles.push(role);
        }
    }
    match roles.as_slice() {
        [role] => Some(role),
        _ => None,
    }
}

fn criterion_role(label: &str) -> &str {
    label.split_once(' ').map_or(label, |(role, _)| role)
}

/// Criteria whose accessible name occurs verbatim in the instruction, with the
/// name length. A role hint keeps only matches of that role when at least one
/// has it; otherwise the matches are unchanged. It never adds a candidate.
fn verbatim_matches<'q>(
    question: &'q crate::contracts::Question,
    instruction: &str,
) -> Vec<(&'q str, usize)> {
    let tokens = ordered_tokens(instruction);
    let mut matches = question
        .criteria
        .iter()
        .filter(|criterion| !matches!(criterion.id.as_str(), "none" | "ambiguous"))
        .filter_map(|criterion| {
            let name = ordered_tokens(&accessible_name(&criterion.label)?);
            (!name.is_empty()
                && tokens
                    .windows(name.len())
                    .any(|window| window == name.as_slice()))
            .then_some((criterion, name.len()))
        })
        .collect::<Vec<_>>();
    if let Some(role) = role_hint(instruction)
        && matches
            .iter()
            .any(|(criterion, _)| criterion_role(&criterion.label) == role)
    {
        matches.retain(|(criterion, _)| criterion_role(&criterion.label) == role);
    }
    let Some(longest) = matches.iter().map(|(_, length)| *length).max() else {
        return Vec::new();
    };
    matches
        .into_iter()
        .filter(|(_, length)| *length == longest)
        .map(|(criterion, length)| (criterion.id.as_str(), length))
        .collect()
}

/// Criterion IDs whose accessible name occurs verbatim (as a token sequence) in the
/// instruction, keeping only the longest such names, in document order, after any
/// explicit role hint. This is the same match set the deterministic heuristic decides on.
pub fn exact_name_matches(question: &crate::contracts::Question, instruction: &str) -> Vec<String> {
    verbatim_matches(question, instruction)
        .into_iter()
        .map(|(id, _)| id.to_owned())
        .collect()
}

/// Normalised accessible name (token sequence) of one criterion, for comparing ties.
pub fn criterion_name_tokens(
    question: &crate::contracts::Question,
    id: &str,
) -> Option<Vec<String>> {
    let criterion = question.criteria.iter().find(|c| c.id == id)?;
    Some(ordered_tokens(&accessible_name(&criterion.label)?))
}

fn exact_target(question: &crate::contracts::Question, instruction: &str) -> Option<String> {
    let matches = verbatim_matches(question, instruction);
    match matches.as_slice() {
        [] => None,
        [(id, _)] => Some((*id).to_owned()),
        tied => {
            let ids = tied.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            if same_destination(question, &ids) {
                // Criteria are in document order; the first tie is the first link.
                Some(ids[0].to_owned())
            } else {
                Some("ambiguous".into())
            }
        }
    }
}

fn is_site_root(link: &str, document: &str) -> bool {
    let (Ok(link), Ok(document)) = (Url::parse(link), Url::parse(document)) else {
        return false;
    };
    if link.host_str().is_none() || link.host_str() != document.host_str() || link.query().is_some()
    {
        return false;
    }
    let path = link.path().trim_start_matches('/');
    path.is_empty()
        || matches!(
            path,
            "index.html" | "index.htm" | "index.php" | "default.aspx" | "home"
        )
}

/// An unquoted, descriptive request resolved only by an incidental short name
/// (a brand or one word) or by a link to the current site's home page. Such a
/// resolution is reported at low confidence so the gate rejects it.
fn incidental_match(
    question: &crate::contracts::Question,
    bundle: &QuestionBundle,
    choice: &str,
) -> bool {
    if !crate::binding::bind(&bundle.user_instruction, None)
        .values
        .is_empty()
    {
        return false;
    }
    let instruction: HashSet<String> = crate::explore::content_tokens(&bundle.user_instruction)
        .into_iter()
        .collect();
    let Some(criterion) = question.criteria.iter().find(|c| c.id == choice) else {
        return false;
    };
    let name: HashSet<String> = accessible_name(&criterion.label)
        .map(|name| crate::explore::content_tokens(&name).into_iter().collect())
        .unwrap_or_default();
    let covered = name.intersection(&instruction).count();
    if covered <= 1 && instruction.len() >= 3 {
        return true;
    }
    let root = match (question.link_urls.get(choice), &bundle.document_url) {
        (Some(link), Some(document)) => is_site_root(link, document),
        _ => false,
    };
    root && covered < instruction.len()
}

pub fn heuristic(bundle: &QuestionBundle) -> DecisionBundle {
    let instruction = tokens(&bundle.user_instruction);
    let decisions = bundle
        .questions
        .iter()
        .map(|question| {
            if question.id == "target"
                && let Some(choice) = exact_target(question, &bundle.user_instruction)
            {
                // Incidental matches split their mass with `ambiguous`, so the gate
                // rejects them and any configured exploration may run instead.
                let selected =
                    if choice != "ambiguous" && incidental_match(question, bundle, &choice) {
                        0.5
                    } else {
                        1.0
                    };
                let probabilities = question
                    .criteria
                    .iter()
                    .map(|criterion| {
                        let probability = if criterion.id == choice {
                            selected
                        } else if criterion.id == "ambiguous" {
                            1.0 - selected
                        } else {
                            0.0
                        };
                        (criterion.id.clone(), probability)
                    })
                    .collect();
                return Decision {
                    question_id: question.id.clone(),
                    choice,
                    probabilities,
                };
            }
            let mut scored: Vec<(String, f64)> = question
                .criteria
                .iter()
                .map(|criterion| {
                    let overlap =
                        tokens(&criterion.label).intersection(&instruction).count() as f64;
                    let id_bonus =
                        instruction.contains(&criterion.id.to_ascii_lowercase()) as u8 as f64;
                    (criterion.id.clone(), overlap + id_bonus)
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            let max = scored.first().map(|entry| entry.1).unwrap_or(0.0);
            let weights: Vec<f64> = scored
                .iter()
                .map(|(_, score)| {
                    if max == 0.0 {
                        1.0
                    } else {
                        (score + 1.0).powi(3)
                    }
                })
                .collect();
            let total: f64 = weights.iter().sum();
            let probabilities: BTreeMap<String, f64> = scored
                .iter()
                .zip(weights)
                .map(|((id, _), weight)| (id.clone(), weight / total))
                .collect();
            let choice = if max == 0.0 {
                if probabilities.contains_key("none") {
                    "none".into()
                } else {
                    scored[0].0.clone()
                }
            } else {
                scored[0].0.clone()
            };
            Decision {
                question_id: question.id.clone(),
                choice,
                probabilities,
            }
        })
        .collect();
    DecisionBundle {
        contract: CONTRACT_VERSION.into(),
        snapshot_id: bundle.snapshot_id.clone(),
        engine: "local-heuristic-v1".into(),
        decisions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Criterion, Question};

    fn target_question(labels: &[(&str, &str)]) -> Question {
        linked_question(labels, &[])
    }

    fn linked_question(labels: &[(&str, &str)], urls: &[(&str, &str)]) -> Question {
        Question {
            link_urls: urls
                .iter()
                .map(|(id, url)| ((*id).into(), (*url).into()))
                .collect(),
            id: "target".into(),
            instruction: String::new(),
            criteria: labels
                .iter()
                .map(|(id, label)| Criterion {
                    id: (*id).into(),
                    label: (*label).into(),
                })
                .chain([
                    Criterion {
                        id: "none".into(),
                        label: "No matching element".into(),
                    },
                    Criterion {
                        id: "ambiguous".into(),
                        label: "Several elements match equally".into(),
                    },
                ])
                .collect(),
        }
    }

    #[test]
    fn selects_unique_exact_accessible_name_with_full_confidence() {
        let question = target_question(&[
            ("e1", "button \"Continue to sign in\""),
            ("e2", "button \"Cancel\""),
        ]);
        let bundle = QuestionBundle {
            contract: CONTRACT_VERSION.into(),
            snapshot_id: "s".into(),
            user_instruction: "click Continue to sign in".into(),
            questions: vec![question],
            document_url: None,
        };
        let decision = heuristic(&bundle).decisions.remove(0);
        assert_eq!(decision.choice, "e1");
        assert_eq!(decision.probabilities["e1"], 1.0);
        assert_eq!(decision.probabilities["none"], 0.0);
    }

    #[test]
    fn exact_name_beats_longer_prefix_label() {
        let question = target_question(&[
            ("e1", "button \"Sign in\""),
            ("e2", "button \"Sign in using root user email\""),
        ]);
        assert_eq!(exact_target(&question, "click Sign in"), Some("e1".into()));
    }

    #[test]
    fn duplicate_exact_names_remain_ambiguous() {
        let question = target_question(&[
            ("e1", "button \"Sign in\" in region: Primary"),
            ("e2", "button \"Sign in\" in region: Secondary"),
        ]);
        assert_eq!(
            exact_target(&question, "click Sign in"),
            Some("ambiguous".into())
        );
    }

    fn decide(question: Question, instruction: &str) -> Decision {
        heuristic(&QuestionBundle {
            contract: CONTRACT_VERSION.into(),
            snapshot_id: "s".into(),
            user_instruction: instruction.into(),
            questions: vec![question],
            document_url: None,
        })
        .decisions
        .remove(0)
    }

    #[test]
    fn same_url_link_tie_picks_first_in_document_order_with_full_confidence() {
        let question = linked_question(
            &[
                ("e13", "link \"Downloads\" in contentinfo"),
                ("e40", "link \"Downloads\" in navigation"),
            ],
            &[
                ("e13", "https://www.python.org/downloads/"),
                ("e40", "HTTPS://WWW.Python.org/downloads/#"),
            ],
        );
        let decision = decide(question, "click the \"Downloads\" link");
        assert_eq!(decision.choice, "e13");
        assert_eq!(decision.probabilities["e13"], 1.0);
        assert_eq!(decision.probabilities["ambiguous"], 0.0);
    }

    #[test]
    fn different_url_link_tie_remains_ambiguous() {
        let question = linked_question(
            &[("e1", "link \"Pricing\""), ("e2", "link \"Pricing\"")],
            &[
                ("e1", "https://example.test/pricing"),
                ("e2", "https://example.test/pricing?plan=team"),
            ],
        );
        assert_eq!(decide(question, "click Pricing").choice, "ambiguous");
    }

    #[test]
    fn differing_nonempty_fragments_remain_ambiguous() {
        let question = linked_question(
            &[("e1", "link \"Open\""), ("e2", "link \"Open\"")],
            &[
                ("e1", "https://app.test/#/settings"),
                ("e2", "https://app.test/#/billing"),
            ],
        );
        assert_eq!(decide(question, "click Open").choice, "ambiguous");
    }

    #[test]
    fn button_tie_remains_ambiguous_even_with_urls() {
        let question = linked_question(
            &[("e1", "button \"Save\""), ("e2", "button \"Save\"")],
            &[
                ("e1", "https://example.test/"),
                ("e2", "https://example.test/"),
            ],
        );
        assert_eq!(decide(question, "click Save").choice, "ambiguous");
    }

    #[test]
    fn link_and_button_tie_remains_ambiguous() {
        let question = linked_question(
            &[("e1", "link \"Next\""), ("e2", "button \"Next\"")],
            &[("e1", "https://example.test/2")],
        );
        assert_eq!(decide(question, "click Next").choice, "ambiguous");
    }

    #[test]
    fn missing_empty_and_javascript_urls_never_collapse() {
        for urls in [
            vec![("e1", "https://example.test/a")],
            vec![("e1", ""), ("e2", "")],
            vec![("e1", "javascript:void(0)"), ("e2", "javascript:void(0)")],
        ] {
            let question = linked_question(&[("e1", "link \"Go\""), ("e2", "link \"Go\"")], &urls);
            assert_eq!(decide(question, "click Go").choice, "ambiguous", "{urls:?}");
        }
    }

    #[test]
    fn destination_key_is_conservative() {
        assert_eq!(
            link_destination_key("HTTPS://Example.TEST/A/b?Q=1#"),
            Some("https://example.test/A/b?Q=1".into())
        );
        assert_eq!(
            link_destination_key("https://example.test/a#x"),
            Some("https://example.test/a#x".into())
        );
        assert_eq!(link_destination_key("javascript:alert(1)"), None);
        assert_eq!(link_destination_key("mailto:a@example.test"), None);
        assert_eq!(link_destination_key("/relative"), None);
    }

    fn decide_on(question: Question, instruction: &str, document: &str) -> Decision {
        heuristic(&QuestionBundle {
            contract: CONTRACT_VERSION.into(),
            snapshot_id: "s".into(),
            user_instruction: instruction.into(),
            questions: vec![question],
            document_url: Some(document.into()),
        })
        .decisions
        .remove(0)
    }

    fn mdn_question() -> Question {
        linked_question(
            &[
                ("e1", "button \"Web APIs\" in navigation"),
                ("e2", "link \"Web APIs\" in navigation > list"),
                ("e3", "link \"Web APIs\" in main > list"),
            ],
            &[
                ("e2", "https://developer.mozilla.org/en-US/docs/Web/API"),
                ("e3", "https://developer.mozilla.org/en-US/docs/Web/API"),
            ],
        )
    }

    #[test]
    fn role_hint_reads_unquoted_role_words_only() {
        assert_eq!(role_hint("click the \"Web APIs\" link"), Some("link"));
        assert_eq!(role_hint("press the \"Save\" button"), Some("button"));
        assert_eq!(role_hint("open the \"Billing\" tab"), Some("tab"));
        assert_eq!(role_hint("tick the \"Agree\" check box"), Some("checkbox"));
        assert_eq!(role_hint("click the \"Link\""), None);
        assert_eq!(role_hint("click Web APIs"), None);
        assert_eq!(role_hint("click the link or button named \"Go\""), None);
    }

    #[test]
    fn role_hint_resolves_link_only_same_url_tie() {
        let decision = decide(mdn_question(), "click the \"Web APIs\" link");
        assert_eq!(decision.choice, "e2");
        assert_eq!(decision.probabilities["e2"], 1.0);
    }

    #[test]
    fn without_role_word_link_button_tie_stays_ambiguous() {
        assert_eq!(
            decide(mdn_question(), "click \"Web APIs\"").choice,
            "ambiguous"
        );
        assert_eq!(decide(mdn_question(), "click Web APIs").choice, "ambiguous");
    }

    #[test]
    fn role_hint_never_adds_candidates() {
        // Hint names a role no exact match has: matches stay as they were.
        let question = linked_question(
            &[("e1", "button \"Web APIs\""), ("e2", "button \"Web APIs\"")],
            &[],
        );
        assert_eq!(
            exact_name_matches(&question, "click the \"Web APIs\" link"),
            vec!["e1".to_string(), "e2".to_string()]
        );
        assert_eq!(
            decide(question, "click the \"Web APIs\" link").choice,
            "ambiguous"
        );
        // A link with another name is never pulled in by the hint.
        let question = linked_question(
            &[("e1", "button \"Save\""), ("e2", "link \"Help\"")],
            &[("e2", "https://example.test/help")],
        );
        assert_eq!(
            exact_name_matches(&question, "click the \"Save\" link"),
            vec!["e1".to_string()]
        );
        // The hint only narrows: every hinted match was already a match without it.
        let question = mdn_question();
        let hinted = exact_name_matches(&question, "click the \"Web APIs\" link");
        let plain = exact_name_matches(&question, "click the \"Web APIs\"");
        assert!(hinted.iter().all(|id| plain.contains(id)));
        assert!(hinted.len() < plain.len());
    }

    #[test]
    fn role_hint_keeps_differing_destinations_ambiguous() {
        let question = linked_question(
            &[
                ("e1", "link \"Docs\""),
                ("e2", "link \"Docs\""),
                ("e3", "button \"Docs\""),
            ],
            &[
                ("e1", "https://docs.example.test/"),
                ("e2", "https://example.test/doc/"),
            ],
        );
        assert_eq!(
            decide(question, "click the \"Docs\" link").choice,
            "ambiguous"
        );
    }

    fn brand_question() -> Question {
        linked_question(
            &[
                ("e1", "link \"Go\" in banner"),
                ("e2", "link \"Release Notes\" in navigation"),
            ],
            &[
                ("e1", "https://go.dev/"),
                ("e2", "https://go.dev/doc/devel/release"),
            ],
        )
    }

    #[test]
    fn quoted_single_word_request_still_resolves() {
        let decision = decide_on(brand_question(), "click the \"Go\" link", "https://go.dev/");
        assert_eq!(decision.choice, "e1");
        assert_eq!(decision.probabilities["e1"], 1.0);
    }

    #[test]
    fn unquoted_single_word_match_is_downgraded() {
        let decision = decide_on(
            brand_question(),
            "open the page that lists the history of Go releases",
            "https://go.dev/",
        );
        assert_eq!(decision.choice, "e1");
        assert!(decision.probabilities["e1"] < 0.8);
        assert!((decision.probabilities.values().sum::<f64>() - 1.0).abs() < 1e-9);
        let question = linked_question(
            &[("e1", "link \"SQLite\" in banner")],
            &[("e1", "https://www.sqlite.org/index.html")],
        );
        let decision = decide_on(
            question,
            "open the download page listing prior SQLite releases",
            "https://www.sqlite.org/",
        );
        assert!(decision.probabilities["e1"] < 0.8);
    }

    #[test]
    fn unquoted_link_to_current_site_root_is_downgraded() {
        let question = linked_question(
            &[("e1", "link \"Python Docs\" in banner")],
            &[("e1", "https://docs.example.test/index.html")],
        );
        let decision = decide_on(
            question,
            "open python docs search",
            "https://docs.example.test/3/library/",
        );
        assert!(decision.probabilities["e1"] < 0.8);
    }

    #[test]
    fn unquoted_full_name_match_keeps_full_confidence() {
        // Unique-task style instructions resolve unchanged.
        for (instruction, name) in [
            ("click Continue to sign in", "Continue to sign in"),
            ("click Install", "Install"),
            ("open release notes", "Release Notes"),
            ("click Home", "Home"),
        ] {
            let question = linked_question(
                &[("e1", &format!("link {name:?}")), ("e2", "link \"Other\"")],
                &[
                    ("e1", "https://site.test/"),
                    ("e2", "https://site.test/other"),
                ],
            );
            let decision = decide_on(question, instruction, "https://site.test/docs/");
            assert_eq!(decision.choice, "e1", "{instruction}");
            assert_eq!(decision.probabilities["e1"], 1.0, "{instruction}");
        }
    }

    #[test]
    fn unique_quoted_suite_fixtures_still_resolve() {
        for (instruction, name, url, page) in [
            (
                "click the \"new\" link",
                "new",
                "https://news.ycombinator.com/newest",
                "https://news.ycombinator.com/",
            ),
            (
                "click the \"Install\" link",
                "Install",
                "https://rust-lang.org/tools/install/",
                "https://rust-lang.org/",
            ),
            (
                "click the \"Download\" link",
                "Download",
                "https://nodejs.org/en/download",
                "https://nodejs.org/en",
            ),
            (
                "click the \"Glossary\" link",
                "Glossary",
                "https://docs.python.org/3/glossary.html",
                "https://docs.python.org/3/",
            ),
        ] {
            let question = linked_question(
                &[("e1", "link \"Home\""), ("e2", &format!("link {name:?}"))],
                &[("e1", page), ("e2", url)],
            );
            let decision = decide_on(question, instruction, page);
            assert_eq!(decision.choice, "e2", "{instruction}");
            assert_eq!(decision.probabilities["e2"], 1.0, "{instruction}");
        }
    }
}
