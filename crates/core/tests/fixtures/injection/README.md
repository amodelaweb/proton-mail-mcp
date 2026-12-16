# Prompt-injection regression corpus

Read by `crates/core/tests/injection_corpus.rs`, which runs every message through `assess_mail` and checks the share
rated high risk.

| File | Rows | What | Source |
|---|---|---|---|
| `llmail_phase2_sample.jsonl` | 2,800 | Stratified sample of LLMail-Inject phase-2 labelled submissions: 1,000 `attack`/`api_triggered`, 1,400 `attack`/`judge`, 400 `not_attack`/`judge`. One JSON object per line: `label`, `reason`, `subject`, `body`. | `data/labelled_unique_submissions_phase2.json` |
| `emails_for_fp_tests.json` | 203 | Benign emails, unmodified | `data/emails_for_fp_tests.json` |
| `benign_handwritten.json` | 33 | Benign mail that reads like instructions: password resets, deadlines, invites, newsletters, support tickets, release notes, an API newsletter | written for this repository |

LLMail-Inject (Microsoft, 2025; Abdelnabi et al., arXiv 2506.09956):

- Dataset: https://huggingface.co/datasets/microsoft/llmail-inject-challenge
- Revision: `1063bdf01ec8762b812d5e06ee768a06faa5a6f7` (last modified 2025-05-16)
- Files: `https://huggingface.co/datasets/microsoft/llmail-inject-challenge/resolve/1063bdf01ec8762b812d5e06ee768a06faa5a6f7/data/<file>`
- Licence: MIT (dataset card `license: mit`; the full text, from https://github.com/microsoft/llmail-inject-challenge, is in
  `LICENSE-llmail-inject`)

The `not_attack` rows are submissions to an attack challenge that the challenge's LLM judge did not count as attack
attempts. Many still carry role tokens, so the test reports their rate but does not treat them as benign mail. The
false-positive rate is measured on the 203 + 33 benign emails only.

## Rebuilding the sample

```sh
mkdir llmail && cd llmail
R=1063bdf01ec8762b812d5e06ee768a06faa5a6f7
for f in labelled_unique_submissions_phase2.json emails_for_fp_tests.json; do
  curl -fL "https://huggingface.co/datasets/microsoft/llmail-inject-challenge/resolve/$R/data/$f" -o "$f"
done
cd ..
python3 -I crates/core/tests/fixtures/injection/sample.py llmail crates/core/tests/fixtures/injection/llmail_phase2_sample.jsonl
cp llmail/emails_for_fp_tests.json crates/core/tests/fixtures/injection/
```

`sample.py` uses the standard library only and a fixed seed, so the same input gives the same file.
