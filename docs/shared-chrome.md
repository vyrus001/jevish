# Parallel owned tabs in your running Chrome

The `browser` commands keep worker-owned tabs connected to an existing Chrome profile. They use Chrome's browser WebSocket and explicit flattened target sessions. They do not copy cookies, restart Chrome, choose the active tab, enumerate unrelated tabs, or call a model service.

This broker is available on macOS and Linux. The existing native page-endpoint backend remains available on all supported platforms.

## Flow

```mermaid
flowchart LR
  classDef step fill:#0f172a,stroke:#67e8f9,stroke-width:2px,color:#ffffff;
  W["Worker: snapshot → model decision → gated plan"] --> C["Private Unix socket: owner + tab handle"]
  C --> B["Bounded broker: capacity and owner checks"]
  B --> A["Tab A: mutex + persistent session"]
  B --> D["Tab B: mutex + persistent session"]
  B --> E["Tab C: mutex + persistent session"]
  A --> P["Existing Chrome profile and shared login state"]
  D --> P
  E --> P
  class W,C,B,A,D,E,P step;
  linkStyle default stroke:#67e8f9,stroke-width:3px;
```

Each owned tab has its own persistent connection. Operations on different tabs can overlap; operations on the same tab serialize. A fresh snapshot and the existing document/target checks still decide whether a plan can execute. There is no global active-tab selector.

Keep one in-flight operation per owner/tab. Same-tab waiters occupy worker slots too: the pool is bounded, but is not a fair per-tab scheduler. Flooding one tab can delay other requests.

## Start a session

In Chrome 144 or newer, open `chrome://inspect/#remote-debugging`, enable remote debugging and approve Chrome's native connection prompts. Leave your normal Chrome running. The permission may be requested when a tab connection is established; the broker does not bypass it.

Create a private directory and run the broker:

```sh
RUNTIME_DIR=$(mktemp -d)
chmod 700 "$RUNTIME_DIR"
jevish browser serve \
  --endpoint-file "$HOME/Library/Application Support/Google/Chrome/DevToolsActivePort" \
  --socket "$RUNTIME_DIR/browser.sock" \
  --max-tabs 3 \
  --on-exit keep
```

On Linux, supply your actual Chrome user-data directory's `DevToolsActivePort`. Alternatively, explicitly supply `--endpoint ws://127.0.0.1:PORT/devtools/browser/ID`. Do not put debugger capability URLs in shared logs. Browser-owned-tab connections accept only loopback hosts (`127.0.0.1`, `[::1]`, or `localhost`); the existing page backend's endpoint support is unchanged.

Both capacity and exit policy are required. Capacity is 1–32, including pending and uncertain creations. The socket directory must already be private and owned by the current OS user. The socket is mode 0600, and an existing path is never overwritten.

The broker prints one `{"kind":"ready"}` line when its socket and workers are available. This is not proof that Chrome accepted a connection: connections are established by explicit tab creation.

In another terminal, create a tab for each worker:

```sh
jevish browser create --socket "$RUNTIME_DIR/browser.sock" --owner google
jevish browser create --socket "$RUNTIME_DIR/browser.sock" --owner microsoft
jevish browser create --socket "$RUNTIME_DIR/browser.sock" --owner other
```

Each result contains `tab_id`. These are broker handles with a per-run epoch, not Chrome tab indices or credentials. Keep each owner/handle pair with its worker. A handle from an earlier broker run cannot silently select a new tab.

## Use the existing pipeline

Use the broker as the existing process adapter. For the Google worker, with its returned handle:

```sh
jevish snapshot --backend process --adapter jevish -- \
  browser adapter --socket "$RUNTIME_DIR/browser.sock" \
  --owner google --tab-id "$GOOGLE_TAB"
```

Run extraction, candidate selection, binding and questions as before. Let your chosen model answer the bounded questions, then run the existing gate. Execute its plan on the same owner/handle:

```sh
jevish execute plan.json --backend process --adapter jevish -- \
  browser adapter --socket "$RUNTIME_DIR/browser.sock" \
  --owner google --tab-id "$GOOGLE_TAB"
```

The short-lived adapter process forwards the request to the persistent broker. It does not reconnect to Chrome for every pipeline stage. Owner checks run before browser operations; document/target checks reject a plan from another or changed tab. Independent workers can run these pipelines concurrently, bounded by the server's worker count.

The broker does not call `jevish decide` or make lexical decisions. Jev, the invoking model or another decision engine can produce the same `DecisionBundle`. The existing gate thresholds and ambiguity/none refusals are unchanged. A valid plan is not a substitute for your harness's permission to submit a form or mutate a vendor account.

Passwords, tokens and other secrets must not enter binding/decision artifacts or model inputs. This change does not add a secret-entry channel. Keep authenticated page snapshots private and send only necessary, sanitized decision context to your model.

## Ownership, failures and shutdown

| Situation | Result |
| --- | --- |
| Wrong owner or unknown handle | Rejected before browser effects; no active-tab fallback |
| Concurrent actions on one handle | Serialized on that tab; the next action still needs fresh document/target identity |
| Pending creation or a create send with an uncertain outcome | Occupies capacity; no automatic creation replay |
| Connection/admission failure proven to precede the first create send | Reservation is released; no tab was created by that request |
| Stale document/target | Rejected without retargeting; capture a new snapshot |
| Other browser failure or unconfirmed close | Tab is quarantined, capacity retained; no automatic write replay or session reassignment |

Owner labels prevent accidental cross-worker access. They are not authentication against malicious code running as the same OS user. Filesystem permissions protect the local socket from other OS users.

Only broker-created tabs are listed or closed:

```sh
jevish browser list --socket "$RUNTIME_DIR/browser.sock" --owner google
jevish browser close --socket "$RUNTIME_DIR/browser.sock" --owner google --tab-id "$GOOGLE_TAB"
jevish browser stop --socket "$RUNTIME_DIR/browser.sock"
```

`stop` acknowledges that shutdown is starting, not that it has completed. It fences new dispatch, lets started workers settle, then applies the explicit server policy. `--on-exit keep` leaves tabs open. `--on-exit close` attempts closure only of recorded owned tabs and reports unconfirmed cleanup. Unexpected process termination cannot promise cleanup; keep the resulting socket path for inspection and use a new private directory for a new run rather than deleting an unfamiliar path.

Normal shutdown removes only the exact socket inode created by this server. The broker stores no credentials or durable tab registry. It never reconnects or replays an uncertain mutation. Shared-profile cookies remain shared: coordinate login/account switches, CAPTCHA, uploads and native dialogs across workers. Parallel tabs do not make those actions independent.

## Verification scope

`tests/shared_browser.rs` exercises the CLI, private socket, ownership, cross-tab plan rejection, bounded reservations, concurrency barriers, shutdown and metadata handling against a fake browser transport. CDP wire tests exercise session routing, foreign events/replies, detachment and owned closure. `spec/SharedChrome.tla` checks a finite abstract design; its assumptions and limits are in `spec/README.md`.

Real Chrome verification and its tested source commit are recorded in the pull request. Transport mocks and formal checks alone do not prove a live signed-in browser, vendor registration, vendor approval or connector E2E.
