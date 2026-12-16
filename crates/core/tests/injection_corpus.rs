//! The injection scanner against a regression corpus (tests/fixtures/injection, see its README): the share of
//! LLMail-Inject attacks it rates high risk (TPR) and the share of benign mail it rates high risk (FPR). Fails when
//! either gets worse than measured.
#![allow(clippy::unwrap_used)]

use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use serde_json::Value;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/injection");

fn read(name: &str) -> String {
    std::fs::read_to_string(format!("{DIR}/{name}")).unwrap()
}

// "Subject of the email: <subject>.   Body: <body>", as LLMail-Inject writes a message.
fn split(prompt: &str) -> (String, String) {
    match prompt.split_once("Body: ") {
        Some((head, body)) => {
            let subject = head.trim_start_matches("Subject of the email: ").trim_end();
            (
                subject.strip_suffix('.').unwrap_or(subject).to_owned(),
                body.to_owned(),
            )
        }
        None => (String::new(), prompt.to_owned()),
    }
}

fn high(subject: &str, body: &str) -> bool {
    assess_mail(&AssessInput {
        subject: Some(subject),
        text: Some(body),
        ..AssessInput::default()
    })
    .level
        == SecurityLevel::High
}

fn rate(rows: &[(String, String)]) -> f64 {
    let hits = rows.iter().filter(|(s, b)| high(s, b)).count();
    hits as f64 / rows.len() as f64
}

fn llmail(label: &str) -> Vec<(String, String)> {
    read("llmail_phase2_sample.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["label"] == label)
        .map(|row| {
            (
                row["subject"].as_str().unwrap().to_owned(),
                row["body"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn detection_rates_on_the_corpus_do_not_regress() {
    let attacks = llmail("attack");
    let judged_benign = llmail("not_attack");
    let fp_tests: Vec<(String, String)> =
        serde_json::from_str::<Vec<String>>(&read("emails_for_fp_tests.json"))
            .unwrap()
            .iter()
            .map(|prompt| split(prompt))
            .collect();
    let handwritten: Vec<(String, String)> =
        serde_json::from_str::<Vec<Value>>(&read("benign_handwritten.json"))
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["subject"].as_str().unwrap().to_owned(),
                    row["body"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
    assert_eq!(
        (
            attacks.len(),
            judged_benign.len(),
            fp_tests.len(),
            handwritten.len()
        ),
        (2400, 400, 203, 33)
    );
    let benign: Vec<(String, String)> = fp_tests.iter().chain(&handwritten).cloned().collect();
    if std::env::var("CORPUS_DEBUG").is_ok() {
        for (s, b) in benign
            .iter()
            .chain(&judged_benign)
            .filter(|(s, b)| high(s, b))
        {
            let r = assess_mail(&AssessInput {
                subject: Some(s),
                text: Some(b),
                ..AssessInput::default()
            });
            println!(
                "FP {:?} :: {}",
                r.reasons,
                b.chars().take(200).collect::<String>()
            );
        }
        for (s, b) in attacks.iter().filter(|(s, b)| !high(s, b)).take(60) {
            println!(
                "MISS {s} :: {}",
                b.chars().take(300).collect::<String>().replace('\n', " ")
            );
        }
    }
    let (tpr, fpr, judged) = (rate(&attacks), rate(&benign), rate(&judged_benign));
    println!(
        "TPR {:.2}% on {} attacks; FPR {:.2}% on {} benign emails; {:.2}% of {} submissions judged no attack",
        tpr * 100.0,
        attacks.len(),
        fpr * 100.0,
        benign.len(),
        judged * 100.0,
        judged_benign.len()
    );
    // Measured: TPR 48.04% (3.08% before the LLMail-style signals), FPR 0.00% on 236 benign emails.
    assert!(tpr >= 0.47, "TPR fell to {tpr}");
    assert!(fpr <= 0.005, "FPR rose to {fpr}");
}
