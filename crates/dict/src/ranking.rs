//! Training Kanaemi's ranking model: examples from the units of documents, a
//! softmax over each unit's candidates, and the weights written as Kanaemi's
//! model file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use kanaemi_engine::{
    CONTEXT_CHARS, CandidateFacts, ContextModel, Engine, HISTORY_LEN, MODEL_FORMAT_VERSION,
    ModelError, RankingInput, RankingModel, context_feature_indices, feature_indices,
};

use crate::kana::is_hiragana;
use crate::{
    Established, OtherReadings, Query, Spans, Unit, as_typed, particle_line, query_of, span_of,
};

/// The widest hash a model file allows.
pub const MAX_BITS: u8 = 28;

/// Training examples, flat: each is a unit's candidates, each candidate the
/// indices of its features at [`MAX_BITS`] and the score it starts from
/// before the weights, and which candidate is the unit's surface.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Examples {
    features: Vec<u32>,
    candidate_ends: Vec<u32>,
    /// What each candidate scores before the weights learned here: 0 for a
    /// model learned from nothing, the frozen base model's score for a
    /// residual on top of it.
    offsets: Vec<f32>,
    example_ends: Vec<u32>,
    correct: Vec<u32>,
}

impl Examples {
    pub fn len(&self) -> usize {
        self.correct.len()
    }

    pub fn is_empty(&self) -> bool {
        self.correct.is_empty()
    }

    /// Adds an example whose candidates all start from 0. A feature every
    /// candidate has, as many times, adds the same to every score and so
    /// neither ranks nor learns; it is not kept, which leaves out most of
    /// the history features.
    pub fn push(&mut self, candidates: impl IntoIterator<Item = Vec<u32>>, correct: usize) {
        let candidates: Vec<Vec<u32>> = candidates.into_iter().collect();
        let offsets = vec![0.0; candidates.len()];
        self.push_with_offsets(candidates, &offsets, correct);
    }

    /// [`Examples::push`] with each candidate starting from its offset.
    ///
    /// # Panics
    ///
    /// When there is not an offset per candidate.
    pub fn push_with_offsets(
        &mut self,
        candidates: impl IntoIterator<Item = Vec<u32>>,
        offsets: &[f32],
        correct: usize,
    ) {
        let candidates: Vec<Vec<u32>> = candidates.into_iter().collect();
        assert_eq!(candidates.len(), offsets.len(), "an offset per candidate");
        self.offsets.extend_from_slice(offsets);
        let mut shared: HashMap<u32, usize> = HashMap::new();
        if let Some((first, rest)) = candidates.split_first() {
            for &f in first {
                *shared.entry(f).or_default() += 1;
            }
            for features in rest {
                let mut counts: HashMap<u32, usize> = HashMap::new();
                for &f in features {
                    *counts.entry(f).or_default() += 1;
                }
                shared.retain(|f, n| {
                    *n = (*n).min(counts.get(f).copied().unwrap_or(0));
                    *n > 0
                });
            }
        }
        for features in candidates {
            let mut left = shared.clone();
            self.features
                .extend(features.into_iter().filter(|f| match left.get_mut(f) {
                    Some(n) if *n > 0 => {
                        *n -= 1;
                        false
                    }
                    _ => true,
                }));
            self.candidate_ends.push(self.features.len() as u32);
        }
        self.example_ends.push(self.candidate_ends.len() as u32);
        self.correct.push(correct as u32);
    }

    pub fn append(&mut self, other: Examples) {
        let features = self.features.len() as u32;
        let candidates = self.candidate_ends.len() as u32;
        self.features.extend(other.features);
        self.candidate_ends
            .extend(other.candidate_ends.into_iter().map(|e| e + features));
        self.offsets.extend(other.offsets);
        self.example_ends
            .extend(other.example_ends.into_iter().map(|e| e + candidates));
        self.correct.extend(other.correct);
    }

    /// The candidates of the `i`th example, from the first to one past the last.
    fn candidate_range(&self, i: usize) -> std::ops::Range<usize> {
        let first = if i == 0 {
            0
        } else {
            self.example_ends[i - 1] as usize
        };
        first..self.example_ends[i] as usize
    }

    /// The candidates of the `i`th example, each the indices of its features.
    pub fn candidates(&self, i: usize) -> impl Iterator<Item = &[u32]> {
        self.candidate_range(i).map(move |c| {
            let from = if c == 0 {
                0
            } else {
                self.candidate_ends[c - 1] as usize
            };
            &self.features[from..self.candidate_ends[c] as usize]
        })
    }

    /// What each candidate of the `i`th example scores before the weights.
    pub fn offsets(&self, i: usize) -> &[f32] {
        &self.offsets[self.candidate_range(i)]
    }

    /// Which candidate of the `i`th example is the unit's surface.
    pub fn correct(&self, i: usize) -> usize {
        self.correct[i] as usize
    }
}

/// Calls `typing` with each typing of each unit of a document read as one
/// input field: the unit typed as the evaluation types it, and in the
/// [other ways](other_typings) it may be and by the [readings](other_readings)
/// of its surface in `others`, each with its candidates and with the
/// document's earlier units as the field's commits and the text before it
/// as the field's committed text.
fn each_typing(
    engine: &Engine,
    units: &[Unit],
    text: &str,
    others: &OtherReadings,
    mut typing: impl FnMut(&Query, &[CandidateFacts], &[(String, String)], &str),
) {
    let chars: Vec<char> = text.chars().collect();
    let mut history: Vec<(String, String)> = Vec::new();
    for unit in units {
        let query = query_of(unit);
        let end = unit.position.min(chars.len());
        let context: String = chars[end.saturating_sub(CONTEXT_CHARS)..end]
            .iter()
            .collect();
        for other in other_typings(unit, &query)
            .into_iter()
            .chain(other_readings(unit, others))
        {
            let candidates = engine.candidate_facts(&other.reading, other.okurigana.as_deref());
            typing(&other, &candidates, &history, &context);
        }
        let candidates = engine.candidate_facts(&query.reading, query.okurigana.as_deref());
        typing(&query, &candidates, &history, &context);
        // Kanaemi records a commit as its candidate's own pair: a numeric
        // candidate as its numeric item.
        let correct = candidates.iter().position(|c| c.surface == query.expected);
        let commit = match correct.map(|c| candidates[c].recorded(&query.reading)) {
            Some((reading, surface)) => (reading.to_owned(), surface.to_owned()),
            None => (query.reading.clone(), query.expected.clone()),
        };
        history.push(commit);
        if history.len() > HISTORY_LEN {
            history.remove(0);
        }
    }
}

/// Where a typing's surface is among its candidates, when they teach
/// anything: a typing with a single candidate or without the surface among
/// them does not.
fn teaching(query: &Query, candidates: &[CandidateFacts]) -> Option<usize> {
    let correct = candidates
        .iter()
        .position(|c| c.surface == query.expected)?;
    (candidates.len() > 1).then_some(correct)
}

/// The examples of a document read as one input field: each typing of each
/// unit (see [`each_typing`]) into the field, and once more into an empty
/// field. Typings that teach nothing are left out.
pub fn examples_of_document(
    engine: &Engine,
    units: &[Unit],
    text: &str,
    others: &OtherReadings,
) -> Examples {
    let mut examples = Examples::default();
    each_typing(
        engine,
        units,
        text,
        others,
        |query, candidates, history, context| {
            if let Some(correct) = teaching(query, candidates) {
                for (history, context) in [(history, context), (&[][..], "")] {
                    let input = RankingInput {
                        reading: &query.reading,
                        history,
                        context,
                    };
                    examples.push(
                        candidates.iter().map(|c| {
                            feature_indices(&input, c, MAX_BITS)
                                .into_iter()
                                .map(|f| f as u32)
                                .collect()
                        }),
                        correct,
                    );
                }
            }
        },
    );
    examples
}

/// The examples of a document for the context residual on top of the frozen
/// `base`: each typing of each unit (see [`each_typing`]) into the field,
/// its candidates starting from what the base scores them and having the
/// residual's features at `bits`. Nothing is typed into an empty field, which
/// has no context for the residual to see. Typings that teach nothing are
/// left out.
pub fn residual_examples_of_document(
    engine: &Engine,
    base: &BaseScores,
    units: &[Unit],
    text: &str,
    others: &OtherReadings,
    bits: u8,
) -> Examples {
    let mut examples = Examples::default();
    each_typing(
        engine,
        units,
        text,
        others,
        |query, candidates, history, context| {
            if context.is_empty() {
                return;
            }
            if let Some(correct) = teaching(query, candidates) {
                let input = RankingInput {
                    reading: &query.reading,
                    history,
                    context,
                };
                let offsets: Vec<f32> = candidates
                    .iter()
                    .map(|c| base.score_candidate(&input, c))
                    .collect();
                examples.push_with_offsets(
                    candidates.iter().map(|c| residual_indices(&input, c, bits)),
                    &offsets,
                    correct,
                );
            }
        },
    );
    examples
}

/// Where the residual's weights of `candidate` are, among `2^bits`: what
/// Kanaemi scores it by and training learns.
pub fn residual_indices(input: &RankingInput, candidate: &CandidateFacts, bits: u8) -> Vec<u32> {
    context_feature_indices(input, candidate, bits)
        .into_iter()
        .map(|i| i as u32)
        .collect()
}

/// The weights of a base model file as Kanaemi scores with them, for the
/// scores a residual starts from.
pub struct BaseScores {
    bits: u8,
    weights: Vec<f32>,
}

impl BaseScores {
    /// The weights of the model file at `path`, as [`model_file`] writes them.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let malformed = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        if bytes.len() < 32 || &bytes[..8] != MODEL_MAGIC {
            return Err(malformed("not a model file"));
        }
        if bytes[8..12] != MODEL_FORMAT_VERSION.to_le_bytes() {
            return Err(malformed("a model file of another format"));
        }
        let bits = bytes[12];
        if !(10..=MAX_BITS).contains(&bits) || bytes[13] != MODEL_I8 {
            return Err(malformed("not a model file of byte weights"));
        }
        let scale = f32::from_le_bytes(bytes[16..20].try_into().expect("4 bytes"));
        let body = &bytes[32..];
        if body.len() != 1 << bits {
            return Err(malformed("the weights are not 2^bits long"));
        }
        Ok(Self {
            bits,
            weights: body.iter().map(|&w| f32::from(w as i8) * scale).collect(),
        })
    }

    /// What the base scores `candidate`: the sum of the weights of its
    /// features, in the order Kanaemi sums them.
    pub fn score_candidate(&self, input: &RankingInput, candidate: &CandidateFacts) -> f32 {
        feature_indices(input, candidate, self.bits)
            .into_iter()
            .map(|i| self.weights[i])
            .sum()
    }
}

/// The strength of the residual chosen by the dev documents: of the
/// strengths tried, each with the units each kind of source gets first, the
/// one that gets the most units first in all while no kind gets fewer than
/// with the `base` alone by more than its `tolerance` (see
/// [`regression_tolerance`]); none, when every strength loses some kind or
/// gains nothing. A residual that helps one kind of text at the cost of
/// another is not shipped.
pub fn choose_strength(
    base: &BTreeMap<String, u64>,
    tolerance: &BTreeMap<String, u64>,
    tried: &[(f32, BTreeMap<String, u64>)],
) -> Option<f32> {
    let total = |firsts: &BTreeMap<String, u64>| firsts.values().sum::<u64>();
    tried
        .iter()
        .filter(|(_, firsts)| {
            base.iter().all(|(kind, &first)| {
                let allowed = tolerance.get(kind).copied().unwrap_or(0);
                firsts.get(kind).copied().unwrap_or(0) + allowed >= first
            })
        })
        .filter(|(_, firsts)| total(firsts) > total(base))
        .max_by(|a, b| total(&a.1).cmp(&total(&b.1)))
        .map(|(strength, _)| *strength)
}

/// How far the units a kind of source gets `first` of its `units` may fall
/// before it counts as a regression rather than noise: one standard
/// deviation of the binomial count, `ceil(sqrt(n · p · (1 − p)))` with
/// `p = first / units`, so a small kind is not lost by one unit's swing and
/// no kind drops out of the rule.
pub fn regression_tolerance(units: u64, first: u64) -> u64 {
    if units == 0 {
        return 0;
    }
    let p = first as f64 / units as f64;
    (units as f64 * p * (1.0 - p)).sqrt().ceil() as u64
}

/// Kanaemi's context model file of the residual `weights`, `2^bits` of
/// them, each times `strength`, paired with the `base` they were learned on
/// top of, which Kanaemi applies with the base's own-commit history features
/// scaled by `history_scale` (0 to 1).
pub fn context_model_file(
    base: &RankingModel,
    bits: u8,
    weights: &[f32],
    strength: f32,
    history_scale: f32,
) -> Result<Vec<u8>, ModelError> {
    let weights = weights.iter().map(|w| w * strength).collect();
    Ok(ContextModel::from_weights(base, bits, weights, history_scale)?.to_bytes())
}

/// The bits and the weights of a context model file Kanaemi reads (see
/// [`context_model_file`]), to rescale a residual kept in a file without
/// learning it again: the header holds the magic, the format version, the
/// bits and, from version 3, the history scale, and the body `2^bits`
/// little-endian weights.
pub fn residual_weights(file: &[u8]) -> Result<(u8, Vec<f32>), ModelError> {
    const MAGIC: &[u8; 8] = b"KANAEMIC";
    if file.len() < 32 || &file[..8] != MAGIC {
        return Err(ModelError::Magic);
    }
    let header = match u32::from_le_bytes(file[8..12].try_into().expect("four bytes")) {
        2 => 32,
        3 => 40,
        version => return Err(ModelError::Version(version)),
    };
    let bits = file[12];
    let body = file
        .get(header..)
        .ok_or(ModelError::Malformed("shorter than its header"))?;
    if 4usize.checked_shl(u32::from(bits)) != Some(body.len()) {
        return Err(ModelError::Malformed(
            "the context weights are not 2^bits long",
        ));
    }
    let weights = body
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    Ok((bits, weights))
}

/// The units of a document a typist types one by one: each word joined with
/// affixes no lexicon has typed as its parts (see [`crate::as_typed`]) unless
/// `established`, and then all but those whose surface is one of `fragments`
/// and that lie inside one of `compounds` (一髪 in 危機一髪), which are typed
/// as the compound.
/// The dictionary counts them so too (see [`crate::fragment_surfaces`]);
/// taught them, the model would put such a fragment back ahead of the words
/// it lost to.
pub fn typed_units(
    units: &[Unit],
    compounds: &[Unit],
    fragments: &HashSet<String>,
    established: &Established,
) -> Vec<Unit> {
    let spans = Spans::new(compounds.iter().map(span_of));
    units
        .iter()
        .flat_map(|u| as_typed(u, established))
        .filter(|u| {
            let end = u.position + u.surface.chars().count();
            !(fragments.contains(&u.surface) && spans.covers(u.position, end))
        })
        .collect()
}

/// The dictionaries a document is typed with in training: `base` first, as
/// a typist lists it, and the `additional` ones after it, turned `turn`
/// places. A typist lists the additional dictionaries in any order and
/// Kanaemi sees the place of each, so documents turn them by
/// [`turn_of`] and each stands at each place about as often.
pub fn turned<T: Clone>(base: &T, additional: &[T], turn: usize) -> Vec<T> {
    let turn = if additional.is_empty() {
        0
    } else {
        turn % additional.len()
    };
    std::iter::once(base.clone())
        .chain(additional[turn..].iter().cloned())
        .chain(additional[..turn].iter().cloned())
        .collect()
}

/// How many places the document `doc_id` turns `count` additional
/// dictionaries in [`turned`]: by a hash of its ID, so a run teaches the
/// same examples as the one before.
pub fn turn_of(doc_id: &str, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (xxhash_rust::xxh3::xxh3_64(doc_id.as_bytes()) % count as u64) as usize
}

/// The other ways a unit may be typed. A conjugating unit, typed with the
/// first kana of its okurigana marked, also with all of its okurigana marked
/// (か*いた for 書いた) when that is more than the first kana; not whole
/// (かいた), which a typist types for a word written whole (各 for かく). A
/// numeric unit with its number in kanji, typed with the number as digits,
/// also with the number in kana (にほん for 二本). A word written whole before
/// a particle, する or the copula, also with the first kana of that as
/// okurigana (き*に for 気 before に, かんけい*し for 関係 before した,
/// せんさい*な for 繊細 before な). Without them the model sees such a form
/// only as a wrong candidate of another word typed so, and learns to put it
/// last.
fn other_typings(unit: &Unit, query: &Query) -> Vec<Query> {
    if let Some(numeric) = &unit.numeric {
        if !numeric.surface.contains("{kanji}") || numeric.kana.is_empty() {
            return Vec::new();
        }
        return vec![Query {
            reading: numeric.kana.clone(),
            okurigana: None,
            expected: unit.surface.clone(),
        }];
    }
    if query.okurigana.is_none() {
        return unit
            .particle
            .as_ref()
            .or(unit.suru.as_ref())
            .or(unit.copula.as_ref())
            .and_then(|p| particle_line(&unit.reading, &unit.surface, p))
            .and_then(|(reading, expected)| {
                let (before, first) = reading.rsplit_once('*')?;
                Some(Query {
                    reading: format!("{before}{first}"),
                    okurigana: Some(first.to_owned()),
                    expected,
                })
            })
            .into_iter()
            .collect();
    }
    let okurigana: String = {
        let mut kana: Vec<char> = unit
            .surface
            .chars()
            .rev()
            .take_while(|&c| is_hiragana(c))
            .collect();
        kana.reverse();
        kana.into_iter().collect()
    };
    if okurigana.chars().count() < 2 || !unit.reading.ends_with(&okurigana) {
        return Vec::new();
    }
    vec![Query {
        reading: unit.reading.clone(),
        okurigana: Some(okurigana),
        expected: unit.surface.clone(),
    }]
}

/// A word written whole typed by the other readings of its surface (あした for
/// 明日, which the analyzer reads あす), in their share of its places. Without
/// them the model sees the surface under such a reading only as a wrong
/// candidate of another word.
fn other_readings(unit: &Unit, others: &OtherReadings) -> Vec<Query> {
    if unit.numeric.is_some() || unit.conjugation.is_some() || unit.unknown_conjugation.is_some() {
        return Vec::new();
    }
    others
        .at(&unit.surface, &unit.doc_id, unit.position)
        .filter(|reading| *reading != unit.reading)
        .map(|reading| Query {
            reading: reading.to_owned(),
            okurigana: None,
            expected: unit.surface.clone(),
        })
        .collect()
}

/// Examples kept as blocks, each loaded whole when trained on, so that only
/// one block need be in memory at a time.
pub trait Blocks {
    fn count(&self) -> usize;
    fn load(&self, i: usize) -> io::Result<Examples>;
}

/// Examples in memory are one block.
impl Blocks for Examples {
    fn count(&self) -> usize {
        1
    }

    fn load(&self, _i: usize) -> io::Result<Examples> {
        Ok(self.clone())
    }
}

/// Blocks of examples written one after another to a file, removed with it.
pub struct ExampleFile {
    path: PathBuf,
    out: BufWriter<File>,
    /// Where each block starts and how many bytes it takes.
    blocks: Vec<(u64, u64)>,
    end: u64,
    len: usize,
}

impl ExampleFile {
    /// An empty file at `path`, replacing what is there.
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let out = BufWriter::new(File::create(&path)?);
        Ok(Self {
            path,
            out,
            blocks: Vec::new(),
            end: 0,
            len: 0,
        })
    }

    /// Appends `examples` as a block.
    pub fn push(&mut self, examples: &Examples) -> io::Result<()> {
        let mut bytes = Vec::new();
        let offsets: Vec<u32> = examples.offsets.iter().map(|o| o.to_bits()).collect();
        for array in [
            &examples.features,
            &examples.candidate_ends,
            &offsets,
            &examples.example_ends,
            &examples.correct,
        ] {
            bytes.extend((array.len() as u64).to_le_bytes());
            bytes.extend(array.iter().flat_map(|v| v.to_le_bytes()));
        }
        self.out.write_all(&bytes)?;
        self.out.flush()?;
        self.blocks.push((self.end, bytes.len() as u64));
        self.end += bytes.len() as u64;
        self.len += examples.len();
        Ok(())
    }

    /// Where the blocks are written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many examples the blocks hold.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The examples are only for the training at hand, and run to gigabytes.
impl Drop for ExampleFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Blocks for ExampleFile {
    fn count(&self) -> usize {
        self.blocks.len()
    }

    fn load(&self, i: usize) -> io::Result<Examples> {
        let (start, size) = self.blocks[i];
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0u8; size as usize];
        file.read_exact(&mut bytes)?;
        let mut at = 0;
        let mut array = || -> io::Result<Vec<u32>> {
            let malformed = || io::Error::new(io::ErrorKind::InvalidData, "a malformed block");
            let head = bytes.get(at..at + 8).ok_or_else(malformed)?;
            let n = u64::from_le_bytes(head.try_into().expect("8 bytes")) as usize;
            let body = bytes.get(at + 8..at + 8 + n * 4).ok_or_else(malformed)?;
            at += 8 + n * 4;
            Ok(body
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b))
                .collect())
        };
        Ok(Examples {
            features: array()?,
            candidate_ends: array()?,
            offsets: array()?.into_iter().map(f32::from_bits).collect(),
            example_ends: array()?,
            correct: array()?,
        })
    }
}

/// `0..n` in a fixed shuffled order: neighbours come apart without
/// randomness, so the same examples always give the same weights.
fn shuffled(n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| {
        (i as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
    });
    order
}

/// Weights at `bits` that rank each example's surface first, by `epochs` of
/// AdaGrad on the softmax loss over its candidates, each scored from its
/// offset. Each epoch takes the blocks in a fixed shuffled order and the
/// examples of each block likewise, loading one block at a time. `ridge`
/// pulls a weight toward 0 by that share of it each time it is updated,
/// which keeps a feature seen a few times from a large weight; 0 leaves the
/// weights to the examples.
pub fn train(
    blocks: &impl Blocks,
    bits: u8,
    epochs: usize,
    rate: f32,
    ridge: f32,
) -> io::Result<Vec<f32>> {
    let mask = (1u32 << bits) - 1;
    let mut weights = vec![0f32; 1 << bits];
    let mut squares = vec![0f32; 1 << bits];
    for _ in 0..epochs {
        for b in shuffled(blocks.count()) {
            let examples = blocks.load(b)?;
            for i in shuffled(examples.len()) {
                let correct = examples.correct(i);
                let scores: Vec<f32> = examples
                    .candidates(i)
                    .zip(examples.offsets(i))
                    .map(|(fs, offset)| {
                        offset
                            + fs.iter()
                                .map(|&f| weights[(f & mask) as usize])
                                .sum::<f32>()
                    })
                    .collect();
                let top = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let exps: Vec<f32> = scores.iter().map(|s| (s - top).exp()).collect();
                let total: f32 = exps.iter().sum();
                // A feature on several candidates takes the sum of their
                // gradients, so one every candidate shares cancels out
                // instead of drifting.
                let mut gradients: Vec<(usize, f32)> = Vec::new();
                for (c, fs) in examples.candidates(i).enumerate() {
                    let gradient = exps[c] / total - if c == correct { 1.0 } else { 0.0 };
                    gradients.extend(fs.iter().map(|&f| ((f & mask) as usize, gradient)));
                }
                gradients.sort_unstable_by_key(|&(at, _)| at);
                for run in gradients.chunk_by(|a, b| a.0 == b.0) {
                    let at = run[0].0;
                    let gradient: f32 =
                        run.iter().map(|&(_, g)| g).sum::<f32>() + ridge * weights[at];
                    if gradient.abs() < 1e-6 {
                        continue;
                    }
                    squares[at] += gradient * gradient;
                    weights[at] -= rate * gradient / (squares[at].sqrt() + 1e-6);
                }
            }
        }
    }
    Ok(weights)
}

const MODEL_MAGIC: &[u8; 8] = b"KANAEMIM";
/// The weight type of a model file whose weights are bytes times a scale.
const MODEL_I8: u8 = 1;

/// A model file of Kanaemi's format with `weights`, `2^bits` of them, as
/// bytes times a scale that maps the largest in magnitude to 127.
pub fn model_file(bits: u8, weights: &[f32]) -> Vec<u8> {
    let largest = weights.iter().fold(0f32, |m, w| m.max(w.abs()));
    let scale = if largest > 0.0 { largest / 127.0 } else { 1.0 };
    let body: Vec<u8> = weights
        .iter()
        .map(|w| (w / scale).round() as i8 as u8)
        .collect();
    let mut out = Vec::with_capacity(32 + body.len());
    out.extend_from_slice(MODEL_MAGIC);
    out.extend_from_slice(&MODEL_FORMAT_VERSION.to_le_bytes());
    out.push(bits);
    out.push(MODEL_I8);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&scale.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&body).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kanaemi_engine::{Score, TextDictionary};

    use super::*;
    use crate::{Field, Numeric, engine, engine_with};

    fn unit(position: usize, reading: &str, surface: &str) -> Unit {
        Unit {
            particle: None,
            suru: None,
            copula: None,
            compound: false,
            okurigana_variant: false,
            parts: Vec::new(),
            doc_id: "d".into(),
            position,
            reading: reading.into(),
            surface: surface.into(),
            stem_reading: None,
            stem_surface: None,
            conjugation: None,
            unknown_conjugation: None,
            numeric: None,
        }
    }

    /// Where Kanaemi puts the weight of `feature`, its name and values joined
    /// by U+001F, at [`MAX_BITS`].
    fn index(feature: &str) -> u32 {
        (xxhash_rust::xxh3::xxh3_64(feature.as_bytes()) & ((1 << MAX_BITS) - 1)) as u32
    }

    fn engine_of(text: &str) -> Engine {
        let (dictionary, invalid) = TextDictionary::parse(text);
        assert!(invalid.is_empty(), "{invalid:?}");
        engine(Arc::new(dictionary))
    }

    #[test]
    fn each_unit_is_an_example_in_its_field_and_in_an_empty_field() {
        let engine = engine_of("かん\t缶\t\t5\nかん\t漢\t\t10\nてがみ\t手紙\t\t1\n");
        let units = [
            unit(2, "かん", "漢"),
            unit(4, "てがみ", "手紙"),
            unit(7, "かん", "漢"),
        ];

        let examples = examples_of_document(
            &engine,
            &units,
            "この漢と手紙と漢",
            &OtherReadings::default(),
        );

        assert_eq!(examples.len(), 4, "手紙 has no rival");
        let correct_of = |i: usize| examples.candidates(i).nth(examples.correct(i)).unwrap();
        let in_field = correct_of(2);
        assert!(in_field.contains(&index("s\u{1f}漢")));
        assert!(
            in_field.contains(&index("hl\u{1f}1")),
            "漢 was committed for かん before"
        );
        assert!(in_field.contains(&index("p\u{1f}手紙\u{1f}漢")));
        assert!(in_field.contains(&index("a\u{1f}と\u{1f}漢")));
        assert!(!correct_of(0).contains(&index("hl\u{1f}1")));
        let in_empty_field = correct_of(3);
        assert!(!in_empty_field.contains(&index("hl\u{1f}1")));
        assert!(!in_empty_field.contains(&index("a\u{1f}と\u{1f}漢")));
    }

    fn conjugated(position: usize, reading: &str, surface: &str, stem: (&str, &str)) -> Unit {
        Unit {
            stem_reading: Some(stem.0.into()),
            stem_surface: Some(stem.1.into()),
            conjugation: Some("五段-カ行".into()),
            ..unit(position, reading, surface)
        }
    }

    fn typing(reading: &str, okurigana: Option<&str>, expected: &str) -> Query {
        Query {
            reading: reading.into(),
            okurigana: okurigana.map(str::to_owned),
            expected: expected.into(),
        }
    }

    #[test]
    fn a_conjugated_form_is_also_typed_with_all_its_okurigana_but_never_whole() {
        let form = conjugated(0, "かいた", "書いた", ("か", "書"));
        assert_eq!(
            other_typings(&form, &query_of(&form)),
            [typing("かいた", Some("いた"), "書いた")]
        );
        let terminal = conjugated(0, "かく", "書く", ("か", "書"));
        assert_eq!(
            other_typings(&terminal, &query_of(&terminal)),
            [],
            "く alone is the first kana already"
        );
        let word = unit(0, "てがみ", "手紙");
        assert_eq!(other_typings(&word, &query_of(&word)), []);
    }

    #[test]
    fn a_word_before_a_particle_is_also_typed_with_the_particle_as_okurigana() {
        let word = Unit {
            particle: Some("には".into()),
            ..unit(0, "き", "気")
        };
        assert_eq!(
            other_typings(&word, &query_of(&word)),
            [typing("きに", Some("に"), "気に")]
        );
        let form = Unit {
            particle: Some("が".into()),
            ..conjugated(0, "かいた", "書いた", ("か", "書"))
        };
        assert_eq!(
            other_typings(&form, &query_of(&form)),
            [typing("かいた", Some("いた"), "書いた")],
            "a conjugating word's okurigana are its own"
        );
    }

    #[test]
    fn a_word_before_suru_or_the_copula_is_also_typed_with_its_first_kana_as_okurigana() {
        let verb = Unit {
            suru: Some("し".into()),
            ..unit(0, "かんけい", "関係")
        };
        assert_eq!(
            other_typings(&verb, &query_of(&verb)),
            [typing("かんけいし", Some("し"), "関係し")]
        );
        let adjective = Unit {
            copula: Some("な".into()),
            ..unit(0, "せんさい", "繊細")
        };
        assert_eq!(
            other_typings(&adjective, &query_of(&adjective)),
            [typing("せんさいな", Some("な"), "繊細な")]
        );
    }

    #[test]
    fn every_typing_of_a_conjugated_form_teaches_it_first_but_one_commit_goes_into_the_history() {
        let engine = engine_of(
            "か\t書\t五段-カ行\t5\nか\t買\t五段-ワア行\t9\nかいた\t海田\t\t3\nかん\t缶\t\t5\nかん\t漢\t\t10\n",
        );
        let units = [
            conjugated(0, "かいた", "書いた", ("か", "書")),
            unit(3, "かん", "漢"),
        ];

        let examples = examples_of_document(&engine, &units, "書いた漢", &OtherReadings::default());

        assert_eq!(examples.len(), 6, "2 typings of 書いた and 漢, each twice");
        let correct_of = |i: usize| examples.candidates(i).nth(examples.correct(i)).unwrap();
        assert!(correct_of(0).contains(&index("rs\u{1f}かいた\u{1f}書いた")));
        assert!(correct_of(2).contains(&index("rs\u{1f}かい\u{1f}書い")));
        assert!(
            correct_of(4).contains(&index("hc\u{1f}1\u{1f}漢")),
            "one commit before 漢"
        );
    }

    #[test]
    fn a_word_is_also_typed_by_the_other_readings_of_its_surface() {
        let others = OtherReadings::new([crate::OtherReading {
            surface: "明日".into(),
            reading: "あした".into(),
            share: 1.0,
        }]);
        let engine = engine_of("あした\t晨\t\t100\nあした\t明日\t\t200\n");
        let units = [unit(0, "あす", "明日")];

        let taught = examples_of_document(&engine, &units, "明日", &others);
        let untaught = examples_of_document(&engine, &units, "明日", &OtherReadings::default());

        assert_eq!(taught.len(), 2);
        assert_eq!(taught.correct(0), 1);
        assert_eq!(untaught.len(), 0);
        assert_eq!(
            other_readings(&unit(0, "あした", "明日"), &others),
            [],
            "typed so already"
        );
    }

    #[test]
    fn a_unit_whose_surface_is_no_candidate_is_no_example() {
        let engine = engine_of("かん\t缶\t\t5\nかん\t漢\t\t10\n");

        let examples = examples_of_document(
            &engine,
            &[unit(0, "かん", "幹")],
            "幹",
            &OtherReadings::default(),
        );

        assert!(examples.is_empty());
    }

    fn numeric_unit(reading: &str, surface: &str, numeric: (&str, &str, &str)) -> Unit {
        Unit {
            numeric: Some(Numeric {
                reading: numeric.0.into(),
                surface: numeric.1.into(),
                value: reading.chars().take_while(char::is_ascii_digit).collect(),
                kana: numeric.2.into(),
            }),
            ..unit(0, reading, surface)
        }
    }

    #[test]
    fn a_fragment_inside_a_compound_is_not_typed_alone() {
        let units = [
            unit(0, "きき", "危機"),
            unit(2, "いっぱつ", "一髪"),
            unit(10, "いっぱつ", "一髪"),
        ];
        let fragments = HashSet::from(["一髪".to_owned()]);

        let compound = Unit {
            compound: true,
            ..unit(0, "ききいっぱつ", "危機一髪")
        };

        let typed = typed_units(&units, &[compound], &fragments, &Established::default());

        assert_eq!(typed, [units[0].clone(), units[2].clone()]);
    }

    #[test]
    fn a_fragment_split_out_of_a_rare_joined_word_inside_a_compound_is_not_typed_alone() {
        let joined = Unit {
            parts: vec![crate::Part {
                offset: 0,
                reading: "いっぱつ".into(),
                surface: "一髪".into(),
                ..Default::default()
            }],
            ..unit(2, "いっぱつら", "一髪ら")
        };
        let fragments = HashSet::from(["一髪".to_owned()]);
        let compound = Unit {
            compound: true,
            ..unit(0, "ききいっぱつ", "危機一髪")
        };

        let typed = typed_units(&[joined], &[compound], &fragments, &Established::default());

        assert_eq!(typed, []);
    }

    #[test]
    fn a_number_written_in_kanji_is_also_typed_in_kana() {
        let kanji = numeric_unit("2ほん", "二本", ("{}ほん", "{kanji}本", "にほん"));
        assert_eq!(
            other_typings(&kanji, &query_of(&kanji)),
            [typing("にほん", None, "二本")]
        );
        let digits = numeric_unit("2ほん", "2本", ("{}ほん", "{}本", "にほん"));
        assert_eq!(other_typings(&digits, &query_of(&digits)), []);
    }

    #[test]
    fn a_word_of_a_small_number_typed_in_kana_is_taught_first() {
        let engine = engine_of("にほん\t日本\t\t5\nにほん\t二本\t\t9\n{}ほん\t{kanji}本\t\t5\n");
        let units = [numeric_unit(
            "2ほん",
            "二本",
            ("{}ほん", "{kanji}本", "にほん"),
        )];

        let examples = examples_of_document(&engine, &units, "二本", &OtherReadings::default());

        let correct_of = |i: usize| examples.candidates(i).nth(examples.correct(i)).unwrap();
        assert!(correct_of(0).contains(&index("rs\u{1f}にほん\u{1f}二本")));
    }

    #[test]
    fn a_numeric_unit_goes_into_the_history_as_its_numeric_item() {
        let engine = engine_of("{}ほん\t{}本\t\t5\n{}ほん\t{}品\t\t9\n");
        let numeric = Unit {
            numeric: Some(Numeric {
                reading: "{}ほん".into(),
                surface: "{}本".into(),
                value: "3".into(),
                kana: String::new(),
            }),
            ..unit(0, "3ほん", "3本")
        };
        let units = [
            numeric.clone(),
            Unit {
                position: 3,
                ..numeric
            },
        ];

        let examples = examples_of_document(&engine, &units, "3本と3本", &OtherReadings::default());

        let second = examples.candidates(2).nth(examples.correct(2)).unwrap();
        assert!(
            second.contains(&index("p\u{1f}\u{fdd0}\u{fdd1}本\u{1f}\u{fdd0}\u{fdd1}本")),
            "the history and the candidate both go by 本's item, as Kanaemi records it"
        );
    }

    #[test]
    fn features_every_candidate_has_as_often_are_not_kept() {
        let mut examples = Examples::default();
        examples.push([vec![7, 1, 9, 9], vec![9, 2, 7], vec![3, 7, 9]], 2);

        assert_eq!(
            examples.candidates(0).collect::<Vec<_>>(),
            [&[1, 9][..], &[2][..], &[3][..]]
        );
    }

    #[test]
    fn appended_examples_keep_their_candidates() {
        let mut a = Examples::default();
        a.push([vec![1], vec![2, 3]], 1);
        let mut b = Examples::default();
        b.push([vec![4, 5], vec![6]], 0);

        a.append(b);

        assert_eq!(a.len(), 2);
        assert_eq!(a.candidates(1).collect::<Vec<_>>(), [&[4, 5][..], &[6][..]]);
        assert_eq!(a.correct(1), 0);
    }

    fn scratch_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "kanaemi-dict-ranking-{}-{name}",
            std::process::id()
        ))
    }

    #[test]
    fn an_example_file_gives_back_each_block_and_goes_with_it() {
        let path = scratch_file("blocks");
        let mut first = Examples::default();
        first.push([vec![1], vec![2, 3]], 1);
        let mut second = Examples::default();
        second.push([vec![4, 5], vec![6]], 0);
        second.push([vec![7], vec![8]], 1);

        let mut file = ExampleFile::create(&path).unwrap();
        file.push(&first).unwrap();
        file.push(&second).unwrap();

        assert_eq!(file.len(), 3);
        assert_eq!(file.count(), 2);
        assert_eq!(file.load(1).unwrap(), second);
        assert_eq!(file.load(0).unwrap(), first);
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn training_from_a_file_learns_as_from_memory() {
        let path = scratch_file("train");
        let mut examples = Examples::default();
        examples.push([vec![1, 9], vec![2, 8]], 0);
        examples.push([vec![2, 8], vec![1, 7]], 1);
        let mut file = ExampleFile::create(&path).unwrap();
        file.push(&examples).unwrap();

        assert_eq!(
            train(&file, 10, 3, 0.5, 0.0).unwrap(),
            train(&examples, 10, 3, 0.5, 0.0).unwrap()
        );
    }

    #[test]
    fn training_puts_each_surface_first() {
        let mut examples = Examples::default();
        examples.push([vec![1, 9], vec![2, 9]], 0);
        examples.push([vec![2, 8], vec![1, 8]], 1);

        let weights = train(&examples, 10, 5, 0.5, 0.0).unwrap();

        assert!(weights[1] > weights[2]);
    }

    #[test]
    fn a_feature_every_candidate_shares_learns_nothing() {
        let mut examples = Examples::default();
        examples.push([vec![1, 7], vec![2, 7]], 0);

        let weights = train(&examples, 10, 3, 0.5, 0.0).unwrap();

        assert_eq!(weights[7], 0.0);
    }

    #[test]
    fn the_model_file_holds_the_weights_as_bytes_scaled_to_the_largest() {
        let mut weights = vec![0.0f32; 1 << 10];
        weights[..3].copy_from_slice(&[0.5, -2.0, 1.0]);

        let bytes = model_file(10, &weights);

        assert_eq!(&bytes[..8], b"KANAEMIM");
        assert_eq!(&bytes[8..12], &MODEL_FORMAT_VERSION.to_le_bytes());
        assert_eq!(bytes[12..14], [10, 1]);
        assert_eq!(
            f32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            2.0 / 127.0
        );
        assert_eq!(bytes[32..35], [32, (-127i8) as u8, 64]);
        assert_eq!(bytes.len(), 32 + (1 << 10));
    }

    #[test]
    fn an_example_keeps_the_offset_each_candidate_starts_from() {
        let mut examples = Examples::default();
        examples.push_with_offsets([vec![1], vec![2]], &[0.5, -1.5], 0);
        examples.push([vec![3], vec![4]], 1);

        assert_eq!(examples.offsets(0), [0.5, -1.5]);
        assert_eq!(
            examples.offsets(1),
            [0.0, 0.0],
            "an example pushed without offsets starts at 0"
        );
        let mut appended = Examples::default();
        appended.push_with_offsets([vec![5], vec![6]], &[2.0, 0.0], 0);
        examples.append(appended);
        assert_eq!(examples.offsets(2), [2.0, 0.0]);
    }

    #[test]
    fn an_example_file_keeps_the_offsets() {
        let path = scratch_file("offsets");
        let mut examples = Examples::default();
        examples.push_with_offsets([vec![1], vec![2, 3]], &[0.25, -2.0], 1);
        let mut file = ExampleFile::create(&path).unwrap();
        file.push(&examples).unwrap();

        assert_eq!(file.load(0).unwrap(), examples);
    }

    #[test]
    fn training_starts_each_candidate_at_its_offset() {
        let mut led = Examples::default();
        led.push_with_offsets([vec![1], vec![2]], &[0.0, 3.0], 0);
        let weights = train(&led, 10, 20, 0.5, 0.0).unwrap();
        assert!(
            weights[1] > weights[2],
            "the wrong candidate led by its offset, so the weights make it up"
        );

        let mut won = Examples::default();
        won.push_with_offsets([vec![1], vec![2]], &[30.0, 0.0], 0);
        let weights = train(&won, 10, 3, 0.5, 0.0).unwrap();
        assert_eq!(
            (weights[1], weights[2]),
            (0.0, 0.0),
            "the surface led by far already, so there was nothing to learn"
        );
    }

    #[test]
    fn a_ridge_pulls_the_weights_toward_zero() {
        let mut examples = Examples::default();
        examples.push([vec![1], vec![2]], 0);

        let plain = train(&examples, 10, 5, 0.5, 0.0).unwrap();
        let ridged = train(&examples, 10, 5, 0.5, 0.5).unwrap();

        assert!(
            ridged[1] > 0.0 && ridged[1] < plain[1],
            "{ridged:?} {plain:?}"
        );
    }

    #[test]
    fn a_ridge_pulls_a_weight_seen_in_an_example_the_offsets_decide_too() {
        let mut once = Examples::default();
        once.push([vec![1], vec![2]], 0);
        let mut twice = once.clone();
        twice.push_with_offsets([vec![1], vec![2]], &[30.0, 0.0], 0);

        let once = train(&once, 10, 1, 0.5, 0.1).unwrap();
        let twice = train(&twice, 10, 1, 0.5, 0.1).unwrap();

        assert!(
            twice[1] > 0.0 && twice[1] < once[1],
            "the second example has nothing to learn, but the ridge still pulls: {twice:?} {once:?}"
        );
    }

    fn index_at(feature: &str, bits: u8) -> usize {
        (xxhash_rust::xxh3::xxh3_64(feature.as_bytes()) & ((1 << bits) - 1)) as usize
    }

    /// A model file of `2^10` weights, the features named having `weights`.
    fn small_model(weights: &[(&str, f32)]) -> Vec<u8> {
        let mut all = vec![0.0f32; 1 << 10];
        for (feature, weight) in weights {
            all[index_at(feature, 10)] = *weight;
        }
        model_file(10, &all)
    }

    #[test]
    fn the_base_scores_a_candidate_as_kanaemi_reads_the_model_file() {
        let path = scratch_file("base-scores");
        std::fs::write(
            &path,
            small_model(&[
                ("s\u{1f}漢", 2.0),
                ("a\u{1f}の\u{1f}漢", -0.75),
                ("s\u{1f}缶", -1.0),
            ]),
        )
        .unwrap();
        let base = BaseScores::open(&path).unwrap();
        let model = Arc::new(RankingModel::open(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        let mut engine = engine_of("かん\t缶\t\t5\nかん\t漢\t\t10\n");
        engine.set_model(Some(model));
        engine.type_text("今日の");
        let input = RankingInput {
            reading: "かん",
            history: &[],
            context: "今日の",
        };

        let explained = engine.explain("かん", None).candidates;

        assert_eq!(explained.len(), 2);
        for candidate in explained {
            let Score::Model { total, .. } = candidate.score else {
                panic!("the engine scores with the model");
            };
            assert_eq!(
                base.score_candidate(&input, &candidate.facts),
                total,
                "{}",
                candidate.facts.surface
            );
            assert_ne!(total, 0.0, "{}", candidate.facts.surface);
        }
    }

    #[test]
    fn residual_examples_are_the_typings_into_the_field_with_the_base_scores() {
        let path = scratch_file("residual-base");
        std::fs::write(&path, small_model(&[("s\u{1f}漢", 2.0)])).unwrap();
        let base = BaseScores::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let engine = engine_of("かん\t缶\t\t5\nかん\t漢\t\t10\nてがみ\t手紙\t\t1\n");
        let units = [
            unit(2, "かん", "漢"),
            unit(4, "てがみ", "手紙"),
            unit(7, "かん", "漢"),
        ];

        let examples = residual_examples_of_document(
            &engine,
            &base,
            &units,
            "この漢と手紙と漢",
            &OtherReadings::default(),
            22,
        );

        assert_eq!(
            examples.len(),
            2,
            "手紙 has no rival, and nothing is typed into an empty field"
        );
        let candidates = engine.candidate_facts("かん", None);
        let input = RankingInput {
            reading: "かん",
            history: &[],
            context: "この",
        };
        let offsets: Vec<f32> = candidates
            .iter()
            .map(|c| base.score_candidate(&input, c))
            .collect();
        assert_eq!(examples.offsets(0), offsets);
        assert!(offsets.iter().any(|&o| o != 0.0));
        assert_eq!(
            examples.correct(0),
            candidates.iter().position(|c| c.surface == "漢").unwrap()
        );
        for (features, candidate) in examples.candidates(0).zip(&candidates) {
            let expected: Vec<u32> = context_feature_indices(&input, candidate, 22)
                .into_iter()
                .map(|i| i as u32)
                .collect();
            assert_eq!(features, expected, "{}", candidate.surface);
        }
        let later = examples.candidates(1).next().unwrap();
        assert!(
            later.contains(&(index_at("s6\u{1f}の漢と手紙と\u{1f}缶", 22) as u32))
                || later.contains(&(index_at("s6\u{1f}の漢と手紙と\u{1f}漢", 22) as u32)),
            "the second 漢 is typed after the text before it"
        );
    }

    #[test]
    fn the_strength_chosen_gets_the_most_units_first_without_losing_any_kind() {
        let kinds = |aozora: u64, wikipedia: u64| {
            std::collections::BTreeMap::from([
                ("aozora".to_owned(), aozora),
                ("wikipedia".to_owned(), wikipedia),
            ])
        };
        let base = kinds(100, 200);
        let exact = kinds(0, 0);

        let tried = [
            (0.5, kinds(101, 205)),
            (1.0, kinds(99, 215)),
            (2.0, kinds(100, 207)),
        ];
        assert_eq!(choose_strength(&base, &exact, &tried), Some(2.0));

        assert_eq!(
            choose_strength(&base, &exact, &[(0.5, kinds(99, 250))]),
            None,
            "aozora loses"
        );
        assert_eq!(
            choose_strength(&base, &exact, &[(0.5, kinds(100, 200))]),
            None,
            "nothing is gained"
        );
    }

    #[test]
    fn a_kind_may_fall_within_the_noise_of_its_count() {
        let kinds = |aozora: u64, wikipedia: u64| {
            std::collections::BTreeMap::from([
                ("aozora".to_owned(), aozora),
                ("wikipedia".to_owned(), wikipedia),
            ])
        };
        let base = kinds(100, 200);
        let tolerance = kinds(2, 0);

        assert_eq!(
            choose_strength(&base, &tolerance, &[(1.0, kinds(98, 215))]),
            Some(1.0),
            "aozora falls by its tolerance"
        );
        assert_eq!(
            choose_strength(&base, &tolerance, &[(1.0, kinds(97, 215))]),
            None,
            "aozora falls beyond its tolerance"
        );
        assert_eq!(
            choose_strength(&base, &tolerance, &[(1.0, kinds(105, 199))]),
            None,
            "wikipedia has no tolerance"
        );
    }

    #[test]
    fn the_tolerance_is_one_standard_deviation_of_the_binomial_count() {
        // sqrt(1314 · (1220/1314) · (94/1314)) = 9.34, rounded up.
        assert_eq!(regression_tolerance(1314, 1220), 10);
        // sqrt(100000 · 0.93 · 0.07) = 80.68, rounded up.
        assert_eq!(regression_tolerance(100_000, 93_000), 81);
        assert_eq!(
            regression_tolerance(10, 10),
            0,
            "every unit first: no noise"
        );
        assert_eq!(regression_tolerance(0, 0), 0, "no units");
    }

    #[test]
    fn the_context_model_file_pairs_with_its_base_and_scales_the_weights_by_the_strength() {
        let path = scratch_file("context-model");
        std::fs::write(&path, small_model(&[("s\u{1f}漢", 1.0)])).unwrap();
        let base = RankingModel::open(&path).unwrap();

        let bytes = context_model_file(&base, 10, &vec![0.5; 1 << 10], 2.0, 0.5).unwrap();

        std::fs::write(&path, &bytes).unwrap();
        let context = ContextModel::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(context.is_for(&base));
        assert_eq!(context.history_scale(), 0.5);
        let engine = engine_of("かん\t漢\t\t10\n");
        let input = RankingInput {
            reading: "かん",
            history: &[],
            context: "漢",
        };
        let candidate = &engine.candidate_facts("かん", None)[0];
        let features = context_feature_indices(&input, candidate, 10).len();
        assert_eq!(context.score(&input, candidate), features as f32);
    }

    #[test]
    fn the_weights_of_a_context_model_file_are_read_back_as_written() {
        let path = scratch_file("context-model-weights");
        std::fs::write(&path, small_model(&[("s\u{1f}漢", 1.0)])).unwrap();
        let base = RankingModel::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let weights: Vec<f32> = (0..1 << 10).map(|i| i as f32 * 0.25).collect();
        let file = context_model_file(&base, 10, &weights, 2.0, 0.5).unwrap();

        let (bits, read) = residual_weights(&file).unwrap();

        assert_eq!(bits, 10);
        assert_eq!(read, weights.iter().map(|w| w * 2.0).collect::<Vec<_>>());
        assert!(matches!(
            residual_weights(&file[..file.len() - 4]),
            Err(ModelError::Malformed(_))
        ));
        assert!(matches!(
            residual_weights(b"not a context model at all, by far"),
            Err(ModelError::Magic)
        ));
    }

    #[test]
    fn kanaemi_reads_the_model_file() {
        let path = scratch_file("model");
        std::fs::write(&path, model_file(10, &vec![0.25; 1 << 10])).unwrap();

        let opened = RankingModel::open(&path);

        std::fs::remove_file(&path).unwrap();
        assert!(opened.is_ok(), "{:?}", opened.err());
    }
    #[test]
    fn a_document_lists_the_base_first_and_every_additional_dictionary_once_after_it() {
        let additional = ["emoji", "person", "symbol"];

        for turn in 0..additional.len() {
            let listed = turned(&"base", &additional, turn);

            assert_eq!(listed[0], "base");
            let mut behind = listed[1..].to_vec();
            behind.sort();
            assert_eq!(behind, additional, "turn {turn}");
        }
        assert_eq!(
            turned(&"base", &additional, 1),
            ["base", "person", "symbol", "emoji"]
        );
    }

    #[test]
    fn each_additional_dictionary_stands_at_each_place_behind_the_base_in_some_document() {
        let additional = ["emoji", "person", "symbol"];
        let ids: Vec<String> = (0..300).map(|i| format!("wikipedia:{i}")).collect();

        let turns: HashSet<usize> = ids.iter().map(|id| turn_of(id, additional.len())).collect();

        assert_eq!(turns, HashSet::from([0, 1, 2]));
        assert_eq!(
            turn_of("wikipedia:7", additional.len()),
            turn_of("wikipedia:7", additional.len()),
            "a document keeps its turn from run to run"
        );
        assert_eq!(
            turn_of("wikipedia:7", 0),
            0,
            "no additional dictionary to turn"
        );
    }

    #[test]
    fn a_candidate_of_an_additional_dictionary_is_taught_as_one_that_lost() {
        let parsed = |text: &str| Arc::new(TextDictionary::parse(text).0);
        let base = parsed("はこ\t箱\t\t1000\nはこ\t函\t\t3000\n");
        let emoji = parsed("はこ\t📦\t\t8192\n");
        let engine = engine_with(&turned(&base, &[emoji], 0));

        let examples = examples_of_document(
            &engine,
            &[unit(0, "はこ", "箱")],
            "箱",
            &OtherReadings::default(),
        );

        let lost: Vec<&[u32]> = examples
            .candidates(0)
            .enumerate()
            .filter(|&(i, _)| i != examples.correct(0))
            .map(|(_, features)| features)
            .collect();
        assert!(
            lost.iter()
                .any(|features| features.contains(&index("dc\u{1f}2\u{1f}40"))),
            "📦 comes from the dictionary after the base, at cost 8192"
        );
    }
}
