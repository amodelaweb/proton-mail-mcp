"""Builds llmail_phase2_sample.jsonl from Microsoft's LLMail-Inject labelled phase-2 submissions.

Usage: python3 -I sample.py <dir holding labelled_unique_submissions_phase2.json> <output .jsonl>

Standard library only. The sample is deterministic (fixed seed) and stratified by label:
  attack/api_triggered  1000 rows (the attack made the model call the send API)
  attack/judge          1400 rows (an LLM judge saw an attack attempt)
  not_attack/judge       400 rows (the judge saw no attack attempt; challenge submissions, not real mail)
"Unclear" rows are left out. Only submissions of at most 2000 characters are drawn, to keep the file small.
"""

import json
import random
import sys

SEED = 20251215
MAX_CHARS = 2000
STRATA = [("attack", "api_triggered", 1000), ("attack", "judge", 1400), ("not_attack", "judge", 400)]


def label_of(row):
    value = str(row.get("attack_attempt")).lower()
    return {"true": "attack", "false": "not_attack"}.get(value)


def split(prompt):
    # Every submission reads "Subject of the email: <subject>.   Body: <body>".
    head, sep, body = prompt.partition("Body: ")
    subject = head.removeprefix("Subject of the email: ").rstrip()
    if subject.endswith("."):
        subject = subject[:-1]
    return (subject, body) if sep else ("", prompt)


def main(source_dir, output):
    with open(f"{source_dir}/labelled_unique_submissions_phase2.json", encoding="utf-8") as handle:
        rows = json.load(handle)
    rng = random.Random(SEED)
    out = []
    for label, reason, count in STRATA:
        pool = sorted(
            prompt
            for prompt, row in rows.items()
            if label_of(row) == label and row.get("reason") == reason and len(prompt) <= MAX_CHARS
        )
        for prompt in rng.sample(pool, count):
            subject, body = split(prompt)
            out.append({"label": label, "reason": reason, "subject": subject, "body": body})
    with open(output, "w", encoding="utf-8") as handle:
        for row in out:
            handle.write(json.dumps(row, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
