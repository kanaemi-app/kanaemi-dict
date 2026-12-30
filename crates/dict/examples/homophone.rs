//! Measure the context residual of the shipped base model on the external
//! homophone benchmarks and on the word set with text before the word.
use kanaemi_core::{Converter, Effect};
use kanaemi_dict::{Field, engine, parse_word_cases};
use kanaemi_engine::{ContextModel, RankingModel, TextDictionary};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const BASE_DICTIONARY: &str = "dictionaries/base.tsv";
const BASE_MODEL: &str = "dictionaries/base.model";
const CONTEXT_MODEL: &str = "dictionaries/base-context.model";
const WORDS: &str = "evaluation/words.tsv";
const BENCHES: [&str; 2] = ["ijidokun", "wikipedia"];

type Query = (String, Option<String>, String);
#[derive(Clone, Debug, Deserialize)]
struct Token {
    s: String,
    y: Option<String>,
    #[serde(default)]
    o: String,
}
impl Token {
    fn query(&self) -> Option<Query> {
        let y = self.y.as_ref()?;
        if self.o.is_empty() {
            Some((y.clone(), None, self.s.clone()))
        } else {
            assert!(y.ends_with(|c: char| c.is_ascii_alphabetic()));
            Some((
                format!("{}{}", &y[..y.len() - 1], self.o),
                Some(self.o.clone()),
                format!("{}{}", self.s, self.o),
            ))
        }
    }
    fn surface(&self) -> String {
        format!("{}{}", self.s, self.o)
    }
}
#[derive(Deserialize)]
struct Skk {
    #[serde(default)]
    context: Vec<Token>,
    #[serde(default)]
    left: Vec<Token>,
    #[serde(default)]
    okuri: String,
    #[serde(default)]
    midashi: String,
}
#[derive(Deserialize)]
struct Row {
    id: String,
    #[serde(default)]
    title: String,
    revision: Option<u64>,
    #[serde(default)]
    context: String,
    #[serde(default)]
    left: String,
    #[serde(default)]
    reading: String,
    #[serde(default)]
    answer: String,
    skk: Skk,
}
fn rows(path: impl AsRef<Path>) -> Vec<Row> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
struct Case {
    id: String,
    key: String,
    context: String,
    history: Vec<Query>,
    reading: String,
    okuri: Option<String>,
    accepted: Vec<String>,
}
fn bench_cases(rows: &[Row]) -> Vec<Case> {
    rows.iter()
        .map(|r| {
            let context = format!("{}{}", r.context, r.left);
            let token_text: String = r
                .skk
                .context
                .iter()
                .chain(&r.skk.left)
                .map(Token::surface)
                .collect();
            assert_eq!(context, token_text, "{} context tokens differ", r.id);
            Case {
                id: r.id.clone(),
                key: r.skk.midashi.clone(),
                context,
                history: r
                    .skk
                    .context
                    .iter()
                    .chain(&r.skk.left)
                    .filter_map(Token::query)
                    .collect(),
                reading: r.reading.clone(),
                okuri: (!r.skk.okuri.is_empty()).then(|| r.skk.okuri.clone()),
                accepted: vec![r.answer.clone()],
            }
        })
        .collect()
}
fn word_cases() -> Vec<Case> {
    parse_word_cases(fs::read_to_string(WORDS).unwrap())
        .unwrap()
        .into_iter()
        .enumerate()
        .filter(|(_, w)| !w.context.is_empty())
        .map(|(i, w)| Case {
            id: format!("word-{i}"),
            key: w.category,
            context: w.context,
            history: Vec::new(),
            reading: w.reading,
            okuri: w.okurigana,
            accepted: w.accepted,
        })
        .collect()
}

/// The rank of the accepted surface in `candidates`, counted from 1.
fn rank_of(candidates: &[String], accepted: &[String]) -> Option<usize> {
    candidates
        .iter()
        .position(|c| accepted.contains(c))
        .map(|i| i + 1)
}

/// The candidates of each case as the engine orders them for a case typed
/// alone: the committed words of its history learned, its context typed,
/// nothing else remembered.
fn convert_all(
    cases: &[Case],
    dictionary: &Arc<TextDictionary>,
    base: &Arc<RankingModel>,
    context: Option<&Arc<ContextModel>>,
) -> Vec<Vec<String>> {
    let mut engine = engine(dictionary.clone());
    engine.set_model(Some(base.clone()));
    engine.set_context_model(context.cloned());
    cases
        .iter()
        .map(|case| {
            engine.start_over();
            for (reading, okurigana, surface) in &case.history {
                engine.learn(&Effect::Committed {
                    reading: reading.clone(),
                    okurigana: okurigana.clone(),
                    surface: surface.clone(),
                });
            }
            engine.type_text(&case.context);
            engine
                .convert(&case.reading, case.okuri.as_deref())
                .into_iter()
                .map(|c| c.surface)
                .collect()
        })
        .collect()
}

/// The scores of one conversion of `cases`, with the rank each case got
/// without the residual (`baseline`) for the counts of cases that changed.
fn measured(cases: &[Case], candidates: &[Vec<String>], baseline: &[Vec<String>]) -> Measured {
    let (mut first, mut third, mut covered, mut improved, mut regressed) = (0, 0, 0, 0, 0);
    let mut groups: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut predictions = Vec::new();
    for ((case, candidates), before) in cases.iter().zip(candidates).zip(baseline) {
        let rank = rank_of(candidates, &case.accepted);
        let hit = rank == Some(1);
        let was = rank_of(before, &case.accepted) == Some(1);
        first += usize::from(hit);
        third += usize::from(rank.is_some_and(|r| r <= 3));
        covered += usize::from(rank.is_some());
        improved += usize::from(hit && !was);
        regressed += usize::from(!hit && was);
        let g = groups.entry(&case.key).or_default();
        g.0 += usize::from(hit);
        g.1 += 1;
        predictions.push(json!({
            "id": case.id,
            "prediction": candidates.first().cloned().unwrap_or_default(),
            "rank": rank,
            "baseline_rank": rank_of(before, &case.accepted),
            "answer": case.accepted,
            "context": case.context,
            "reading": case.reading,
            "top3": candidates.iter().take(3).collect::<Vec<_>>(),
        }));
    }
    let n = cases.len() as f64;
    let macro_top1 = groups
        .values()
        .map(|(a, b)| *a as f64 / *b as f64)
        .sum::<f64>()
        / groups.len() as f64;
    Measured {
        scores: json!({
            "n": cases.len(),
            "top1": first,
            "top1_pct": 100.0 * first as f64 / n,
            "top3_pct": 100.0 * third as f64 / n,
            "coverage_pct": 100.0 * covered as f64 / n,
            "macro_top1_pct": 100.0 * macro_top1,
            "improved": improved,
            "regressed": regressed,
        }),
        predictions,
    }
}
struct Measured {
    scores: Value,
    predictions: Vec<Value>,
}

fn write_jsonl(path: impl AsRef<Path>, values: &[Value]) {
    fs::write(
        path,
        values.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
}
fn sha256_of(path: impl AsRef<Path>) -> String {
    Sha256::digest(fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(2..=3).contains(&args.len()) {
        eprintln!(
            "Usage: homophone DATASET_FOLDER OUTPUT_FOLDER [CONTEXT_MODEL]\nDATASET_FOLDER is a checkout of ja-homophone-bench; CONTEXT_MODEL is {CONTEXT_MODEL} unless given."
        );
        std::process::exit(2);
    }
    let dataset = Path::new(&args[0]);
    let output = Path::new(&args[1]);
    let context_path = args
        .get(2)
        .map_or_else(|| PathBuf::from(CONTEXT_MODEL), PathBuf::from);
    fs::create_dir_all(output).unwrap();
    let (dictionary, invalid) = TextDictionary::parse(fs::read_to_string(BASE_DICTIONARY).unwrap());
    assert!(invalid.is_empty());
    let dictionary = Arc::new(dictionary);
    let base = Arc::new(RankingModel::open(BASE_MODEL).unwrap());
    let context = Arc::new(ContextModel::open(&context_path).unwrap());
    if !context.is_for(&base) {
        eprintln!(
            "{} was not trained on {BASE_MODEL}: the residual pairs with one base model",
            context_path.display()
        );
        std::process::exit(1);
    }
    let mut report = json!({
        "base_fingerprint": base.fingerprint(),
        "context_model": context_path.display().to_string(),
        "baseline": {},
        "results": {},
        "conditions": {
            "choices_used": false,
            "right_used": false,
            "context_used": true,
            "preceding_commits_used": true,
            "reset_each_question": true,
            "base_training_overlap": "not excluded; the base model was trained partly on Wikipedia",
        },
    });
    let mut sets: Vec<(&str, Vec<Case>)> = BENCHES
        .iter()
        .map(|name| {
            (
                *name,
                bench_cases(&rows(dataset.join(format!("data/{name}.jsonl")))),
            )
        })
        .collect();
    sets.push(("words", word_cases()));
    for (name, cases) in &sets {
        eprintln!("{name}: {} cases", cases.len());
        let without = convert_all(cases, &dictionary, &base, None);
        let with = convert_all(cases, &dictionary, &base, Some(&context));
        let baseline = measured(cases, &without, &without);
        let mut result = measured(cases, &with, &without);
        if BENCHES.contains(name) {
            for (p, r) in result
                .predictions
                .iter_mut()
                .zip(rows(dataset.join(format!("data/{name}.jsonl"))))
            {
                if let Some(revision) = r.revision {
                    p["title"] = json!(r.title);
                    p["revision"] = json!(revision);
                }
            }
        }
        write_jsonl(
            output.join(format!("{name}-predictions.jsonl")),
            &result.predictions,
        );
        report["baseline"][name] = baseline.scores;
        report["results"][name] = result.scores;
    }
    let mut inputs = vec![
        ("base.tsv".to_owned(), PathBuf::from(BASE_DICTIONARY)),
        ("base.model".to_owned(), PathBuf::from(BASE_MODEL)),
        ("context.model".to_owned(), context_path),
        ("words.tsv".to_owned(), PathBuf::from(WORDS)),
    ];
    for name in BENCHES {
        inputs.push((
            format!("dataset/{name}.jsonl"),
            dataset.join("data").join(format!("{name}.jsonl")),
        ));
    }
    for (name, path) in inputs {
        report["sha256"][name] = json!(sha256_of(path));
    }
    fs::copy(dataset.join("LICENSE.md"), output.join("SOURCE-LICENSE.md")).unwrap();
    fs::copy(dataset.join("README.md"), output.join("SOURCE-README.md")).unwrap();
    fs::write(
        output.join("report.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skk_okuri_becomes_a_marked_kanaemi_query() {
        let token: Token = serde_json::from_str(r#"{"s":"納","y":"おさm","o":"め"}"#).unwrap();
        assert_eq!(
            token.query(),
            Some(("おさめ".into(), Some("め".into()), "納め".into()))
        );
        let token: Token = serde_json::from_str(r#"{"s":"税","y":"ぜい"}"#).unwrap();
        assert_eq!(token.query(), Some(("ぜい".into(), None, "税".into())));
        let token: Token = serde_json::from_str(r#"{"s":"を"}"#).unwrap();
        assert_eq!(token.query(), None);
    }

    #[test]
    fn a_bench_row_is_typed_with_its_context_and_the_words_committed_before() {
        let row: Row = serde_json::from_str(
            r#"{"id":"w-1","title":"T","revision":3,"context":"税を","left":"納め","reading":"おさめ","answer":"納め","skk":{"context":[{"s":"税","y":"ぜい"},{"s":"を"}],"left":[{"s":"納","y":"おさm","o":"め"}],"okuri":"め","midashi":"おさm"}}"#,
        )
        .unwrap();
        let case = bench_cases(std::slice::from_ref(&row)).remove(0);
        assert_eq!(case.context, "税を納め");
        assert_eq!(
            case.history,
            vec![
                ("ぜい".into(), None, "税".into()),
                ("おさめ".into(), Some("め".into()), "納め".into())
            ]
        );
        assert_eq!(case.okuri.as_deref(), Some("め"));
        assert_eq!(case.key, "おさm");
    }

    #[test]
    fn the_scores_count_the_cases_that_changed_against_the_baseline() {
        let cases = vec![
            Case {
                id: "a".into(),
                key: "k".into(),
                context: String::new(),
                history: Vec::new(),
                reading: "r".into(),
                okuri: None,
                accepted: vec!["正".into()],
            },
            Case {
                id: "b".into(),
                key: "k".into(),
                context: String::new(),
                history: Vec::new(),
                reading: "r".into(),
                okuri: None,
                accepted: vec!["正".into()],
            },
            Case {
                id: "c".into(),
                key: "l".into(),
                context: String::new(),
                history: Vec::new(),
                reading: "r".into(),
                okuri: None,
                accepted: vec!["正".into()],
            },
        ];
        let baseline = vec![
            vec!["正".into(), "誤".into()],
            vec!["誤".into(), "正".into()],
            vec!["誤".into()],
        ];
        let with = vec![
            vec!["誤".into(), "正".into()],
            vec!["正".into(), "誤".into()],
            vec!["誤".into()],
        ];
        let measured = measured(&cases, &with, &baseline);
        assert_eq!(measured.scores["top1"], 1);
        assert_eq!(measured.scores["improved"], 1);
        assert_eq!(measured.scores["regressed"], 1);
        assert_eq!(
            measured.scores["coverage_pct"].as_f64().unwrap().round(),
            67.0
        );
        assert_eq!(measured.predictions[0]["rank"], 2);
        assert_eq!(measured.predictions[0]["baseline_rank"], 1);
        assert_eq!(measured.predictions[2]["rank"], Value::Null);
    }
}
