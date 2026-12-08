//! Evaluate a frozen-base context residual on external homophone and prose data.
use kanaemi_core::{Converter, Effect};
use kanaemi_dict::{Field, engine, parse_word_cases};
use kanaemi_engine::{ContextModel, RankingModel, Score, TextDictionary, context_feature_indices};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const BITS: u8 = 22;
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
    tokens: Vec<Token>,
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
    #[serde(default)]
    text: String,
    skk: Skk,
}
fn rows(path: impl AsRef<Path>) -> Vec<Row> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
fn is_dev(title: &str) -> bool {
    xxhash_rust::xxh3::xxh3_64(title.as_bytes()).is_multiple_of(5)
}
#[derive(Clone)]
struct Case {
    id: String,
    key: String,
    context: String,
    history: Vec<Query>,
    reading: String,
    okuri: Option<String>,
    accepted: Vec<String>,
}
fn history(tokens: impl Iterator<Item = Token>) -> Vec<Query> {
    tokens.filter_map(|t| t.query()).collect()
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
                history: history(r.skk.context.iter().chain(&r.skk.left).cloned()),
                reading: r.reading.clone(),
                okuri: (!r.skk.okuri.is_empty()).then(|| r.skk.okuri.clone()),
                accepted: vec![r.answer.clone()],
            }
        })
        .collect()
}
fn train_cases(rows: &[Row], dev: Option<bool>) -> Vec<Case> {
    let mut cases = Vec::new();
    for r in rows
        .iter()
        .filter(|r| dev.is_none_or(|d| is_dev(&r.title) == d))
    {
        let text: String = r.skk.tokens.iter().map(Token::surface).collect();
        assert_eq!(text, r.text);
        let (mut context, mut previous) = (String::new(), Vec::new());
        for (i, t) in r.skk.tokens.iter().enumerate() {
            if let Some((reading, okuri, answer)) = t.query() {
                cases.push(Case {
                    id: format!("{}-{i}", r.id),
                    key: reading.clone(),
                    context: context.clone(),
                    history: previous.clone(),
                    reading: reading.clone(),
                    okuri: okuri.clone(),
                    accepted: vec![answer.clone()],
                });
                previous.push((reading, okuri, answer));
            }
            context.push_str(&t.surface());
        }
    }
    cases
}
#[derive(Clone)]
struct Candidate {
    surface: String,
    feature_surface: String,
    base: f32,
    okuri: bool,
    kana_filled: bool,
    favorite: f64,
    dictionary: usize,
    cost: u32,
}
struct Prepared {
    case: Case,
    candidates: Vec<Candidate>,
    okuri_first: bool,
    correct: Option<usize>,
}
fn prepare(
    cases: Vec<Case>,
    dict: &Arc<TextDictionary>,
    base: &Arc<RankingModel>,
) -> Vec<Prepared> {
    let mut e = engine(dict.clone());
    e.set_model(Some(base.clone()));
    cases
        .into_iter()
        .map(|case| {
            e.start_over();
            for (r, o, s) in &case.history {
                e.learn(&Effect::Committed {
                    reading: r.clone(),
                    okurigana: o.clone(),
                    surface: s.clone(),
                });
            }
            e.type_text(&case.context);
            let explained = e.explain(&case.reading, case.okuri.as_deref());
            let candidates: Vec<_> = explained
                .candidates
                .into_iter()
                .map(|c| {
                    let Score::Model { total, .. } = c.score else {
                        panic!("base model required")
                    };
                    Candidate {
                        feature_surface: c.facts.recorded(&case.reading).1.to_owned(),
                        kana_filled: c
                            .facts
                            .template
                            .as_ref()
                            .is_some_and(|(r, _)| r.contains("\u{fdd0}kana\u{fdd1}")),
                        surface: c.facts.surface,
                        base: total,
                        okuri: c.okuri,
                        favorite: c.favorite.unwrap_or(0.0),
                        dictionary: c.facts.dictionary,
                        cost: c.facts.cost,
                    }
                })
                .collect();
            let correct = candidates
                .iter()
                .position(|c| case.accepted.contains(&c.surface));
            Prepared {
                case,
                candidates,
                okuri_first: explained.okuri_first_applied,
                correct,
            }
        })
        .collect()
}
fn encoded(p: &Prepared) -> Vec<Vec<u32>> {
    p.candidates
        .iter()
        .map(|c| {
            context_feature_indices(&p.case.context, &c.feature_surface, BITS)
                .into_iter()
                .map(|i| i as u32)
                .collect()
        })
        .collect()
}

struct Encoded {
    fs: Vec<Vec<u32>>,
    base: Vec<f32>,
    correct: usize,
}
fn fit<'a>(prepared: impl Iterator<Item = &'a Prepared>, epochs: usize) -> Vec<f32> {
    let data: Vec<_> = prepared
        .filter(|p| p.correct.is_some() && p.candidates.len() > 1)
        .map(|p| Encoded {
            fs: encoded(p),
            base: p.candidates.iter().map(|c| c.base).collect(),
            correct: p.correct.unwrap(),
        })
        .collect();
    let mut order: Vec<_> = (0..data.len()).collect();
    order.sort_by_key(|&i| {
        (i as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
    });
    let (mut weights, mut squares) = (vec![0f32; 1 << BITS], vec![0f32; 1 << BITS]);
    for _ in 0..epochs {
        for &i in &order {
            let d = &data[i];
            let scores: Vec<f32> =
                d.fs.iter()
                    .zip(&d.base)
                    .map(|(fs, b)| b + fs.iter().map(|&f| weights[f as usize]).sum::<f32>())
                    .collect();
            let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let exps: Vec<_> = scores.iter().map(|s| (s - max).exp()).collect();
            let total: f32 = exps.iter().sum();
            let mut gradients = Vec::new();
            for (c, fs) in d.fs.iter().enumerate() {
                let g = exps[c] / total - if c == d.correct { 1.0 } else { 0.0 };
                gradients.extend(fs.iter().map(|&f| (f as usize, g)));
            }
            gradients.sort_unstable_by_key(|&(i, _)| i);
            for run in gradients.chunk_by(|a, b| a.0 == b.0) {
                let at = run[0].0;
                let g = run.iter().map(|(_, g)| g).sum::<f32>() + 0.1 * weights[at];
                squares[at] += g * g;
                weights[at] -= 0.3 * g / (squares[at].sqrt() + 1e-6);
            }
        }
    }
    weights
}
fn prediction(p: &Prepared, delta: &[f32], alpha: f32) -> (Option<usize>, String, Vec<String>) {
    let scores: Vec<_> = p
        .candidates
        .iter()
        .zip(delta)
        .map(|(c, d)| c.base + alpha * d)
        .collect();
    let mut order: Vec<_> = (0..p.candidates.len()).collect();
    order.sort_by(|&ai, &bi| {
        let (a, b) = (&p.candidates[ai], &p.candidates[bi]);
        b.favorite
            .total_cmp(&a.favorite)
            .then_with(|| {
                if p.okuri_first {
                    b.okuri.cmp(&a.okuri)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.kana_filled.cmp(&b.kana_filled))
            .then_with(|| scores[bi].total_cmp(&scores[ai]))
            .then_with(|| {
                (a.dictionary, a.cost, a.surface.as_bytes()).cmp(&(
                    b.dictionary,
                    b.cost,
                    b.surface.as_bytes(),
                ))
            })
    });
    let rank = order
        .iter()
        .position(|&i| p.case.accepted.contains(&p.candidates[i].surface))
        .map(|i| i + 1);
    let top = order
        .first()
        .map(|&i| p.candidates[i].surface.clone())
        .unwrap_or_default();
    let top3 = order
        .iter()
        .take(3)
        .map(|&i| p.candidates[i].surface.clone())
        .collect();
    (rank, top, top3)
}
fn deltas(prepared: &[Prepared], weights: &[f32]) -> Vec<Vec<f32>> {
    prepared
        .iter()
        .map(|p| {
            encoded(p)
                .iter()
                .map(|fs| fs.iter().map(|&f| weights[f as usize]).sum())
                .collect()
        })
        .collect()
}
fn measure_cached(prepared: &[Prepared], ds: &[Vec<f32>], alpha: f32) -> (Value, Vec<Value>) {
    let (mut top1, mut top3, mut coverage, mut improved, mut regressed) = (0, 0, 0, 0, 0);
    let mut groups: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut rr = 0.0;
    let mut predictions = Vec::new();
    for (p, delta) in prepared.iter().zip(ds) {
        let (rank, top, three) = prediction(p, delta, alpha);
        let was = p.correct == Some(0);
        let hit = rank == Some(1);
        top1 += usize::from(hit);
        top3 += usize::from(rank.is_some_and(|r| r <= 3));
        coverage += usize::from(rank.is_some());
        improved += usize::from(!was && hit);
        regressed += usize::from(was && !hit);
        rr += rank.map_or(0.0, |r| 1.0 / r as f64);
        let g = groups.entry(&p.case.key).or_default();
        g.0 += usize::from(hit);
        g.1 += 1;
        predictions.push(json!({"id":p.case.id,"prediction":top,"rank":rank,"baseline_rank":p.correct.map(|i|i+1),"answer":p.case.accepted,"reading":p.case.reading,"context":p.case.context,"top3":three}));
    }
    let n = prepared.len() as f64;
    (
        json!({"n":prepared.len(),"top1":top1,"top1_pct":100.0*top1 as f64/n,"top3_pct":100.0*top3 as f64/n,"coverage_pct":100.0*coverage as f64/n,"mrr":rr/n,"macro_top1_pct":100.0*groups.values().map(|(a,b)|*a as f64 / *b as f64).sum::<f64>()/groups.len() as f64,"improved":improved,"regressed":regressed}),
        predictions,
    )
}
#[derive(Deserialize)]
struct NaturalDocument {
    doc_id: String,
    source_id: String,
    text: String,
    units: Vec<kanaemi_dict::Unit>,
}
fn natural_cases_from(path: &str) -> Vec<Case> {
    let docs: Vec<NaturalDocument> =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let mut cases = Vec::new();
    for d in docs {
        let chars: Vec<_> = d.text.chars().collect();
        for u in d.units {
            let q = kanaemi_dict::query_of(&u);
            let at = u.position.min(chars.len());
            cases.push(Case {
                id: format!("{}:{}", d.doc_id, at),
                key: d.source_id.clone(),
                context: chars[at.saturating_sub(64)..at].iter().collect(),
                history: Vec::new(),
                reading: q.reading,
                okuri: q.okurigana,
                accepted: vec![q.expected],
            });
        }
    }
    cases
}
fn word_cases() -> Vec<Case> {
    parse_word_cases(fs::read_to_string("evaluation/words.tsv").unwrap())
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

fn write_jsonl(path: impl AsRef<Path>, values: &[Value]) {
    fs::write(
        path,
        values.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
}

fn measured(
    prepared: &[Prepared],
    dict: &Arc<TextDictionary>,
    base: &Arc<RankingModel>,
    context: Option<&Arc<ContextModel>>,
) -> (Value, Vec<Value>) {
    let mut engine = engine(dict.clone());
    engine.set_model(Some(base.clone()));
    engine.set_context_model(context.cloned());
    let (mut first, mut third, mut covered, mut improved, mut regressed) = (0, 0, 0, 0, 0);
    let mut groups: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut predictions = Vec::new();
    for p in prepared {
        engine.start_over();
        for (r, o, s) in &p.case.history {
            engine.learn(&Effect::Committed {
                reading: r.clone(),
                okurigana: o.clone(),
                surface: s.clone(),
            });
        }
        engine.type_text(&p.case.context);
        let candidates = engine.convert(&p.case.reading, p.case.okuri.as_deref());
        let rank = candidates
            .iter()
            .position(|c| p.case.accepted.contains(&c.surface))
            .map(|i| i + 1);
        let hit = rank == Some(1);
        let was = p.correct == Some(0);
        first += usize::from(hit);
        third += usize::from(rank.is_some_and(|r| r <= 3));
        covered += usize::from(rank.is_some());
        improved += usize::from(hit && !was);
        regressed += usize::from(!hit && was);
        let g = groups.entry(&p.case.key).or_default();
        g.0 += usize::from(hit);
        g.1 += 1;
        predictions.push(json!({"id":p.case.id,"prediction":candidates.first().map(|c|c.surface.as_str()).unwrap_or_default(),"rank":rank,"baseline_rank":p.correct.map(|i|i+1),"answer":p.case.accepted,"context":p.case.context,"reading":p.case.reading,"top3":candidates.iter().take(3).map(|c|&c.surface).collect::<Vec<_>>() }));
    }
    let n = prepared.len() as f64;
    (
        json!({"n":prepared.len(),"top1":first,"top1_pct":100.0*first as f64/n,"top3_pct":100.0*third as f64/n,"coverage_pct":100.0*covered as f64/n,"macro_top1_pct":100.0*groups.values().map(|(a,b)|*a as f64 / *b as f64).sum::<f64>()/groups.len() as f64,"improved":improved,"regressed":regressed}),
        predictions,
    )
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!(
            "Usage: homophone DATASET_FOLDER OUTPUT_FOLDER\nRun scripts/homophone-sample.py BUILD_FOLDER OUTPUT_FOLDER first."
        );
        std::process::exit(2);
    }
    let dataset = Path::new(&args[0]);
    let output = Path::new(&args[1]);
    fs::create_dir_all(output).unwrap();
    let (d, invalid) = TextDictionary::parse(fs::read_to_string("dictionaries/base.tsv").unwrap());
    assert!(invalid.is_empty());
    let dict = Arc::new(d);
    let base = Arc::new(RankingModel::open("dictionaries/base.model").unwrap());
    let source_rows = rows(dataset.join("data/wikipedia-train.jsonl"));
    eprintln!("Preparing training and development candidates");
    let training = prepare(train_cases(&source_rows, Some(false)), &dict, &base);
    let dev = prepare(train_cases(&source_rows, Some(true)), &dict, &base);
    let natural_train = prepare(
        natural_cases_from(output.join("natural-train.json").to_str().unwrap()),
        &dict,
        &base,
    );
    let natural_dev = prepare(
        natural_cases_from(output.join("natural-dev.json").to_str().unwrap()),
        &dict,
        &base,
    );
    let weights = fit(training.iter().chain(natural_train.iter()), 3);
    let wds = deltas(&dev, &weights);
    let nds = deltas(&natural_dev, &weights);
    let wb = measure_cached(&dev, &wds, 0.0).0;
    let nb = measure_cached(&natural_dev, &nds, 0.0).0;
    let mut selection = Vec::new();
    let mut best = 0.0;
    let mut alpha = 0.0;
    for a in [0.1, 0.25, 0.5, 1.0, 2.0] {
        let w = measure_cached(&dev, &wds, a).0;
        let n = measure_cached(&natural_dev, &nds, a).0;
        let wg = w["top1_pct"].as_f64().unwrap() - wb["top1_pct"].as_f64().unwrap();
        let ng = n["top1_pct"].as_f64().unwrap() - nb["top1_pct"].as_f64().unwrap();
        if ng >= 0.0 && wg + ng > best {
            best = wg + ng;
            alpha = a;
        }
        selection.push(json!({"alpha":a,"wiki":w,"natural":n}));
    }
    eprintln!("Selected residual strength {alpha}; refitting");
    let weights = fit(
        training
            .iter()
            .chain(natural_train.iter())
            .chain(dev.iter())
            .chain(natural_dev.iter()),
        3,
    );
    let context = ContextModel::from_weights(
        &base,
        BITS,
        weights.into_iter().map(|w| alpha * w).collect(),
    )
    .unwrap();
    fs::write(output.join("ranking-context.model"), context.to_bytes()).unwrap();
    let context = Arc::new(ContextModel::open(output.join("ranking-context.model")).unwrap());
    let mut report = json!({"base_fingerprint":base.fingerprint(),"bits":BITS,"epochs":3,"rate":0.3,"ridge":0.1,"alpha":alpha,"selection":selection,"baseline":{},"results":{},"conditions":{"choices_used":false,"right_used":false,"context_used":true,"preceding_commits_used":true,"reset_each_question":true,"prose_sample":"seven non-Wikipedia sources; first 3 eval documents per source, at most 500 eligible units per document","base_training_overlap":"not excluded; production base was trained partly on Wikipedia","status":"exploratory; not evidence of general typing improvement"}});
    let mut sets = Vec::new();
    for name in ["ijidokun", "wikipedia"] {
        sets.push((
            name,
            prepare(
                bench_cases(&rows(dataset.join(format!("data/{name}.jsonl")))),
                &dict,
                &base,
            ),
        ));
    }
    sets.push(("words", prepare(word_cases(), &dict, &base)));
    sets.push((
        "natural",
        prepare(
            natural_cases_from(output.join("natural-documents.json").to_str().unwrap()),
            &dict,
            &base,
        ),
    ));
    for (name, prepared) in sets {
        let (baseline, _) = measured(&prepared, &dict, &base, None);
        let (metric, mut predictions) = measured(&prepared, &dict, &base, Some(&context));
        if ["ijidokun", "wikipedia"].contains(&name) {
            for (p, r) in predictions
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
            &predictions,
        );
        report["baseline"][name] = baseline;
        report["results"][name] = metric;
    }
    let mut inputs = vec![
        (
            "base.tsv".to_owned(),
            Path::new("dictionaries/base.tsv").to_path_buf(),
        ),
        (
            "base.model".to_owned(),
            Path::new("dictionaries/base.model").to_path_buf(),
        ),
    ];
    for name in ["ijidokun.jsonl", "wikipedia.jsonl", "wikipedia-train.jsonl"] {
        inputs.push((format!("dataset/{name}"), dataset.join("data").join(name)));
    }
    for name in [
        "natural-train.json",
        "natural-dev.json",
        "natural-documents.json",
        "ranking-context.model",
    ] {
        inputs.push((name.to_owned(), output.join(name)));
    }
    for (name, path) in inputs {
        report["sha256"][name] = json!(
            Sha256::digest(fs::read(path).unwrap())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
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
}
