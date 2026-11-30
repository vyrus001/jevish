# Desktop fork import

Imported five patches from
`/Users/Apple/Desktop/jevish-browser/references/fork-patches/`, based on
upstream commit `2b8a55729b195c4df8d26f1b3301caabebf08011`.

Included changes:

- Preserve link URLs and collapse exact-name ties only for links sharing one HTTP(S) destination.
- Narrow exact-name matches using explicit role hints; downgrade incidental matches.
- Run the full pipeline in one process and CDP connection.
- Add targeted freshness checks, full-tree fallback, and diagnostic audit mode.
- Add experimental background-tab exploration.

Existing bounded navigation waits and controlled-input persistence checks remain intact.
Exploration reuses the existing socket timeout helper, including TLS support.

## Single-process execution

```bash
jevish run 'click the "Docs" link' \
  --operation click \
  --endpoint ws://127.0.0.1:9222/devtools/page/PAGE_ID \
  --artifacts ./artifacts \
  --profile ./profile.json
```

`run` uses the deterministic heuristic, not an external model.
The separate pipeline commands remain available.
`run` and `execute` accept `--freshness targeted|full|audit`, defaulting to `targeted`.

## Exploration warning

Unlike the fork, this import defaults to `--explore off`.
The fork's notes report repeatable wrong clicks in holdout tests.
Use `--explore auto` only for supervised experiments in an isolated browser profile.
`--explore always` is diagnostic only.
Background navigation can have external effects; URL filters do not guarantee read-only behavior.

The Desktop skill bundle was not installed or used to replace existing harness instructions.

For supervised page selection by the model already running the skill, see
[invoking-model exploration](model-exploration.md).
