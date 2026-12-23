//! Pure-Rust local classifier judge backend (§13 M7).
//!
//! Trains an L2-regularized multinomial logistic regression model on exported
//! review decisions + graph/generator/text/embedding features, stores it as a
//! compact JSON artifact, and serves confident verdicts locally at $0 while
//! letting uncertain pairs fall through to the next ready backend in
//! `[judge].order`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use kbx_core::{Direction, Graph, NONE, VerdictDirection};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::{
    Availability, CandidateView, Decision, Judge, JudgeContext, JudgeError, JudgeId, Verdict,
};

/// Default probability threshold above which the classifier decides locally.
pub const DEFAULT_MIN_CONFIDENCE: f64 = 0.85;

/// Default L2 regularization strength for training.
pub const DEFAULT_L2: f64 = 0.1;

/// Compact, pure-Rust multinomial logistic regression model stored as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifierModel {
    pub version: u32,
    pub model_name: String,
    /// Class labels: `"none"` (reject) plus ontology relation names.
    pub labels: Vec<String>,
    /// Ordered feature names matching each row of `weights`.
    pub features: Vec<String>,
    /// `[labels.len()][features.len()]` weight matrix.
    pub weights: Vec<Vec<f64>>,
    /// `[labels.len()]` bias vector.
    pub biases: Vec<f64>,
    pub default_min_confidence: f64,
    pub trained_examples: usize,
    pub l2: f64,
}

/// One labeled pair used to train or evaluate [`ClassifierModel`].
#[derive(Debug, Clone)]
pub struct TrainingExample {
    pub view: CandidateView,
    /// Canonical relation name for accepted pairs, or `"none"` for rejected pairs.
    pub label: String,
    /// Optional cosine similarity between note vectors from `.kbx/search-index.sqlite`.
    pub cosine: Option<f64>,
}

/// Summary statistics produced by [`train_classifier`].
#[derive(Debug, Clone)]
pub struct TrainingMetrics {
    pub examples: usize,
    pub labels: usize,
    pub features: usize,
    pub train_accuracy: f64,
    pub loo_accuracy: Option<f64>,
}

impl ClassifierModel {
    /// Loads and validates a model JSON file from `path`.
    pub fn load(path: &Path) -> Result<ClassifierModel, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let model: ClassifierModel =
            serde_json::from_str(&text).map_err(|e| format!("invalid classifier model: {e}"))?;
        if model.version != 1
            || model.labels.is_empty()
            || model.weights.len() != model.labels.len()
            || model.biases.len() != model.labels.len()
            || model
                .weights
                .iter()
                .any(|row| row.len() != model.features.len())
        {
            return Err("classifier model dimensions or version are invalid".to_string());
        }
        Ok(model)
    }

    /// Saves the model to `path` as pretty JSON.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize classifier model: {e}"))?;
        fs::write(path, json).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Predicts `(best_label, probability)` using softmax over learned logits.
    pub fn predict(&self, feats: &BTreeMap<String, f64>) -> (String, f64) {
        let mut logits = Vec::with_capacity(self.labels.len());
        for (c, bias) in self.biases.iter().enumerate() {
            let mut z = *bias;
            for (f_idx, fname) in self.features.iter().enumerate() {
                if let Some(&val) = feats.get(fname) {
                    z += self.weights[c][f_idx] * val;
                }
            }
            logits.push(z);
        }
        let probs = softmax(&logits);
        let mut best_idx = 0usize;
        let mut best_p = probs[0];
        for (i, &p) in probs.iter().enumerate().skip(1) {
            if p > best_p {
                best_p = p;
                best_idx = i;
            }
        }
        (self.labels[best_idx].clone(), best_p)
    }
}

/// Extracts a deterministic sparse feature map from a [`CandidateView`] plus an
/// optional embedding cosine similarity.
pub fn extract_features(view: &CandidateView, cosine: Option<f64>) -> BTreeMap<String, f64> {
    let mut feats = BTreeMap::new();

    // 1. Generator flags & numeric scores parsed from `why_proposed`.
    for entry in &view.why_proposed {
        if let Some((gen_name, rest)) = entry.split_once(':') {
            feats.insert(format!("gen:{gen_name}"), 1.0);
            if let Ok(score) = rest.parse::<f64>()
                && score.is_finite()
            {
                let clamped = score.clamp(0.0, 5.0) / 5.0;
                feats.insert(format!("gen_score:{gen_name}"), clamped);
            } else if gen_name == "schema_gap" {
                feats.insert(format!("schema_gap:{rest}"), 1.0);
            }
        } else {
            feats.insert(format!("gen:{entry}"), 1.0);
        }
    }
    feats.insert(
        "why_count".to_string(),
        (view.why_proposed.len() as f64).min(5.0) / 5.0,
    );

    // 2. Class pair indicators (ordered and unordered).
    feats.insert(
        format!("ordered_cls:{}->{}", view.src.class, view.dst.class),
        1.0,
    );
    let (c_lo, c_hi) = if view.src.class <= view.dst.class {
        (view.src.class.as_str(), view.dst.class.as_str())
    } else {
        (view.dst.class.as_str(), view.src.class.as_str())
    };
    feats.insert(format!("unordered_cls:{c_lo}-{c_hi}"), 1.0);
    if view.src.class == view.dst.class {
        feats.insert("same_class".to_string(), 1.0);
    }

    // 3. Lexical / title overlap features.
    let src_title_terms = token_set(&view.src.title);
    let dst_title_terms = token_set(&view.dst.title);
    let src_exc_terms = token_set(&view.src.excerpt);
    let dst_exc_terms = token_set(&view.dst.excerpt);
    let title_jaccard = jaccard(&src_title_terms, &dst_title_terms);
    let excerpt_jaccard = jaccard(&src_exc_terms, &dst_exc_terms);
    if title_jaccard > 0.0 {
        feats.insert("title_jaccard".to_string(), title_jaccard);
    }
    if excerpt_jaccard > 0.0 {
        feats.insert("excerpt_jaccard".to_string(), excerpt_jaccard);
    }
    let src_title_lc = view.src.title.trim().to_ascii_lowercase();
    let dst_title_lc = view.dst.title.trim().to_ascii_lowercase();
    if src_title_lc.len() >= 3
        && view
            .dst
            .excerpt
            .to_ascii_lowercase()
            .contains(&src_title_lc)
    {
        feats.insert("src_title_in_dst_excerpt".to_string(), 1.0);
    }
    if dst_title_lc.len() >= 3
        && view
            .src
            .excerpt
            .to_ascii_lowercase()
            .contains(&dst_title_lc)
    {
        feats.insert("dst_title_in_src_excerpt".to_string(), 1.0);
    }
    let la = view.src.excerpt.len().max(1) as f64;
    let lb = view.dst.excerpt.len().max(1) as f64;
    feats.insert("len_ratio".to_string(), la.min(lb) / la.max(lb));

    // 4. Optional embedding cosine similarity.
    if let Some(c) = cosine
        && c.is_finite()
    {
        feats.insert("vec_cosine".to_string(), c.clamp(-1.0, 1.0));
    }

    feats
}

/// Trains a deterministic L2-regularized multinomial logistic regression model.
pub fn train_classifier(
    examples: &[TrainingExample],
    model_name: &str,
    l2: f64,
    min_confidence: f64,
) -> Result<(ClassifierModel, TrainingMetrics), String> {
    if examples.len() < 2 {
        return Err("at least 2 labelled review pairs are required to train a classifier".into());
    }
    let extracted: Vec<(BTreeMap<String, f64>, &str)> = examples
        .iter()
        .map(|ex| (extract_features(&ex.view, ex.cosine), ex.label.as_str()))
        .collect();

    let model = fit_logistic(&extracted, model_name, l2, min_confidence)?;
    let train_correct = extracted
        .iter()
        .filter(|(feats, label)| model.predict(feats).0 == *label)
        .count();
    let train_accuracy = train_correct as f64 / extracted.len() as f64;

    let loo_accuracy = if extracted.len() >= 4 && extracted.len() <= 200 {
        let mut loo_correct = 0usize;
        for holdout in 0..extracted.len() {
            let subset: Vec<(BTreeMap<String, f64>, &str)> = extracted
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != holdout)
                .map(|(_, pair)| pair.clone())
                .collect();
            if let Ok(sub_model) = fit_logistic(&subset, model_name, l2, min_confidence)
                && sub_model.predict(&extracted[holdout].0).0 == extracted[holdout].1
            {
                loo_correct += 1;
            }
        }
        Some(loo_correct as f64 / extracted.len() as f64)
    } else {
        None
    };

    let metrics = TrainingMetrics {
        examples: examples.len(),
        labels: model.labels.len(),
        features: model.features.len(),
        train_accuracy,
        loo_accuracy,
    };
    Ok((model, metrics))
}

fn fit_logistic(
    data: &[(BTreeMap<String, f64>, &str)],
    model_name: &str,
    l2: f64,
    min_confidence: f64,
) -> Result<ClassifierModel, String> {
    let mut label_set: BTreeSet<String> = BTreeSet::new();
    let mut feat_set: BTreeSet<String> = BTreeSet::new();
    for (feats, label) in data {
        label_set.insert((*label).to_string());
        for k in feats.keys() {
            feat_set.insert(k.clone());
        }
    }
    if label_set.len() < 2 {
        return Err(
            "training data must include at least 2 distinct labels (e.g. an accepted relation and rejected `none`)"
                .into(),
        );
    }
    let labels: Vec<String> = label_set.into_iter().collect();
    let features: Vec<String> = feat_set.into_iter().collect();
    let label_idx: HashMap<&str, usize> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| (l.as_str(), i))
        .collect();
    let feat_idx: HashMap<&str, usize> = features
        .iter()
        .enumerate()
        .map(|(i, f)| (f.as_str(), i))
        .collect();

    let rows: Vec<(Vec<(usize, f64)>, usize)> = data
        .iter()
        .map(|(feats, label)| {
            let sparse: Vec<(usize, f64)> = feats
                .iter()
                .filter_map(|(k, &v)| feat_idx.get(k.as_str()).map(|&idx| (idx, v)))
                .collect();
            (sparse, label_idx[*label])
        })
        .collect();

    let num_c = labels.len();
    let num_f = features.len();
    let n = rows.len() as f64;
    let l2 = l2.max(1e-4);

    let mut weights = vec![vec![0.0; num_f]; num_c];
    let mut biases = vec![0.0; num_c];
    let mut grad_w = vec![vec![0.0; num_f]; num_c];
    let mut grad_b = vec![0.0; num_c];

    let epochs = 300usize;
    for epoch in 0..epochs {
        for row in &mut grad_w {
            row.fill(0.0);
        }
        grad_b.fill(0.0);

        for (sparse, target) in &rows {
            let mut logits = Vec::with_capacity(num_c);
            for c in 0..num_c {
                let mut z = biases[c];
                for &(f, v) in sparse {
                    z += weights[c][f] * v;
                }
                logits.push(z);
            }
            let probs = softmax(&logits);
            for (c, &p) in probs.iter().enumerate() {
                let diff = p - if c == *target { 1.0 } else { 0.0 };
                grad_b[c] += diff;
                for &(f, v) in sparse {
                    grad_w[c][f] += diff * v;
                }
            }
        }

        let lr = 0.6 / (1.0 + 0.005 * epoch as f64);
        for c in 0..num_c {
            biases[c] -= lr * (grad_b[c] / n);
            for f in 0..num_f {
                let g = grad_w[c][f] / n + l2 * weights[c][f];
                weights[c][f] -= lr * g;
            }
        }
    }

    Ok(ClassifierModel {
        version: 1,
        model_name: model_name.to_string(),
        labels,
        features,
        weights,
        biases,
        default_min_confidence: min_confidence.clamp(0.05, 1.0),
        trained_examples: data.len(),
        l2,
    })
}

/// Loads mean L2-normalized per-note embedding vectors from
/// `<vault>/.kbx/search-index.sqlite` if present. Returns an empty map if the
/// search index does not exist or has no vectors.
pub fn load_note_vectors(vault: &Path, graph: &Graph) -> HashMap<String, Vec<f32>> {
    load_note_vectors_from(&vault.join(".kbx/search-index.sqlite"), graph)
}

/// Loads mean L2-normalized per-note embedding vectors from an explicit
/// `search-index.sqlite` path (supporting relocated `--state-dir`).
pub fn load_note_vectors_from(index_path: &Path, graph: &Graph) -> HashMap<String, Vec<f32>> {
    let Ok(sconn) = Connection::open_with_flags(index_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return HashMap::new();
    };
    let mut vec_by_hash: HashMap<String, Vec<f32>> = HashMap::new();
    if let Ok(mut stmt) =
        sconn.prepare("SELECT text_hash, vector FROM texts WHERE vector IS NOT NULL")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
    {
        for row in rows.flatten() {
            let (hash, bytes) = row;
            let (chunks, _) = bytes.as_chunks::<4>();
            let vec: Vec<f32> = chunks.iter().map(|c| f32::from_le_bytes(*c)).collect();
            if !vec.is_empty() {
                vec_by_hash.insert(hash, vec);
            }
        }
    }
    if vec_by_hash.is_empty() {
        return HashMap::new();
    }

    let mut sums: HashMap<String, Vec<f32>> = HashMap::new();
    if let Ok(mut stmt) = graph
        .connection()
        .prepare("SELECT id, text_hash FROM sections")
        && let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    {
        for row in rows.flatten() {
            let (note_id, hash) = row;
            if let Some(v) = vec_by_hash.get(&hash) {
                sums.entry(note_id)
                    .and_modify(|acc| {
                        if acc.len() == v.len() {
                            for (a, b) in acc.iter_mut().zip(v.iter()) {
                                *a += *b;
                            }
                        }
                    })
                    .or_insert_with(|| v.clone());
            }
        }
    }
    for v in sums.values_mut() {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }
    sums
}

/// Cosine similarity between two L2-normalized note vectors if both exist.
pub fn cosine_between(vectors: &HashMap<String, Vec<f32>>, src: &str, dst: &str) -> Option<f64> {
    let a = vectors.get(src)?;
    let b = vectors.get(dst)?;
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    Some(dot as f64)
}

/// Local classifier judge backend implementing [`Judge`].
#[derive(Debug, Clone)]
pub struct ClassifierJudge {
    model_path: Option<PathBuf>,
    model_label: String,
    min_confidence: f64,
    vault: Option<PathBuf>,
}

impl ClassifierJudge {
    /// Creates a `ClassifierJudge` from an optional model file path, optional
    /// confidence threshold override, and optional vault root (for resolving
    /// relative paths and optional search-index vectors).
    pub fn new(
        configured_path: Option<&str>,
        min_confidence_override: Option<f64>,
        vault: Option<&Path>,
    ) -> ClassifierJudge {
        let resolved = configured_path.map(|raw| {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else if let Some(v) = vault {
                v.join(p)
            } else {
                p
            }
        });
        let loaded = resolved
            .as_deref()
            .and_then(|p| ClassifierModel::load(p).ok());
        let model_label = loaded
            .as_ref()
            .map(|m| m.model_name.clone())
            .or_else(|| {
                configured_path.map(|s| {
                    Path::new(s)
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or(s)
                        .to_string()
                })
            })
            .unwrap_or_else(|| "unconfigured".to_string());
        let min_confidence = min_confidence_override
            .or_else(|| loaded.as_ref().map(|m| m.default_min_confidence))
            .unwrap_or(DEFAULT_MIN_CONFIDENCE);
        ClassifierJudge {
            model_path: resolved,
            model_label,
            min_confidence,
            vault: vault.map(Path::to_path_buf),
        }
    }
}

#[async_trait]
impl Judge for ClassifierJudge {
    fn id(&self) -> JudgeId {
        JudgeId::Classifier
    }

    fn model(&self) -> &str {
        &self.model_label
    }

    fn min_confidence(&self) -> Option<f64> {
        Some(self.min_confidence)
    }

    async fn available(&self) -> Availability {
        let Some(path) = &self.model_path else {
            return Availability::NotInstalled;
        };
        if !path.is_file() {
            return Availability::NotInstalled;
        }
        match ClassifierModel::load(path) {
            Ok(_) => Availability::Ready,
            Err(_) => Availability::Unreachable,
        }
    }

    async fn judge(
        &self,
        batch: &[CandidateView],
        ctx: &JudgeContext,
    ) -> Result<Vec<Verdict>, JudgeError> {
        let path = self.model_path.as_deref().ok_or_else(|| {
            JudgeError::Failed(
                JudgeId::Classifier,
                "no classifier model configured under [judge.classifier]".to_string(),
            )
        })?;
        let model =
            ClassifierModel::load(path).map_err(|e| JudgeError::Failed(JudgeId::Classifier, e))?;
        let vectors = self
            .vault
            .as_deref()
            .and_then(|v| {
                let g = Graph::open_read_only(&v.join(".kbx/graph.sqlite")).ok()?;
                Some(load_note_vectors(v, &g))
            })
            .unwrap_or_default();

        let threshold = self.min_confidence;
        let mut verdicts = Vec::with_capacity(batch.len());
        for view in batch {
            let cos = cosine_between(&vectors, &view.src.id, &view.dst.id);
            let feats = extract_features(view, cos);
            let (pred_label, prob) = model.predict(&feats);
            let in_vocab = ctx.ontology.judge.vocabulary.contains(&pred_label);

            let (decision, rel, direction) = if prob >= threshold {
                if pred_label == NONE {
                    (Decision::Reject, NONE.to_string(), None)
                } else if in_vocab
                    && ctx
                        .ontology
                        .orient(&pred_label, &view.src.class, &view.dst.class)
                        .is_some()
                {
                    let dir =
                        if ctx.ontology.effective_direction(&pred_label) == Direction::FromModel {
                            Some(VerdictDirection::SrcToDst)
                        } else {
                            None
                        };
                    (Decision::Accept, pred_label.clone(), dir)
                } else {
                    (Decision::Unsure, NONE.to_string(), None)
                }
            } else {
                let rel = if in_vocab {
                    pred_label.clone()
                } else {
                    NONE.to_string()
                };
                (Decision::Unsure, rel, None)
            };

            verdicts.push(Verdict {
                cid: view.cid.clone(),
                decision,
                rel,
                direction,
                confidence: prob.clamp(0.0, 1.0),
                rationale: format!(
                    "classifier predicted `{pred_label}` (p={prob:.2}, threshold={threshold:.2})"
                ),
                cost_usd: Some(0.0),
                cached_tokens: None,
            });
        }
        Ok(verdicts)
    }
}

fn softmax(logits: &[f64]) -> Vec<f64> {
    let max_z = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let exps: Vec<f64> = logits.iter().map(|&z| (z - max_z).exp()).collect();
    let sum: f64 = exps.iter().sum();
    if sum <= 0.0 || !sum.is_finite() {
        return vec![1.0 / logits.len().max(1) as f64; logits.len()];
    }
    exps.into_iter().map(|e| e / sum).collect()
}

fn token_set(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 3)
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    if inter == 0 {
        return 0.0;
    }
    let union = a.len() + b.len() - inter;
    inter as f64 / union as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoteView;
    use kbx_core::{EXAMPLE_ONTOLOGY, Ontology};

    fn make_view(cid: &str, src_cls: &str, dst_cls: &str, why: &[&str]) -> CandidateView {
        CandidateView {
            cid: cid.to_string(),
            src: NoteView {
                id: format!("{cid}-a"),
                class: src_cls.to_string(),
                title: "Deploy Service".to_string(),
                excerpt: "Follow the deployment checklist.".to_string(),
            },
            dst: NoteView {
                id: format!("{cid}-b"),
                class: dst_cls.to_string(),
                title: "Canary Concept".to_string(),
                excerpt: "Traffic shifting concept.".to_string(),
            },
            why_proposed: why.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn logistic_classifier_learns_separable_patterns_and_outputs_calibrated_probs() {
        let mut examples = Vec::new();
        for i in 0..8 {
            examples.push(TrainingExample {
                view: make_view(
                    &format!("pos-{i}"),
                    "Procedure",
                    "Concept",
                    &["schema_gap:depends_on", "adamic_adar:0.90"],
                ),
                label: "depends_on".to_string(),
                cosine: Some(0.85),
            });
            examples.push(TrainingExample {
                view: make_view(
                    &format!("neg-{i}"),
                    "Entity",
                    "Note",
                    &["alias_cooccur:'foo'"],
                ),
                label: NONE.to_string(),
                cosine: Some(0.10),
            });
        }

        let (model, metrics) =
            train_classifier(&examples, "test-cls", 0.05, DEFAULT_MIN_CONFIDENCE).unwrap();
        assert_eq!(metrics.train_accuracy, 1.0);
        assert_eq!(metrics.loo_accuracy, Some(1.0));

        let pos_feats = extract_features(
            &make_view("q1", "Procedure", "Concept", &["schema_gap:depends_on"]),
            Some(0.85),
        );
        let (lbl, p) = model.predict(&pos_feats);
        assert_eq!(lbl, "depends_on");
        assert!(p >= 0.85, "expected high confidence, got {p}");

        let neg_feats = extract_features(
            &make_view("q2", "Entity", "Note", &["alias_cooccur:'bar'"]),
            Some(0.10),
        );
        let (lbl_n, pn) = model.predict(&neg_feats);
        assert_eq!(lbl_n, NONE);
        assert!(pn >= 0.85, "expected high confidence reject, got {pn}");

        // Ambiguous mixed features yield lower probability (< threshold) -> falls through!
        let ambig_feats = extract_features(&make_view("q3", "Concept", "Concept", &[]), Some(0.45));
        let (_, p_ambig) = model.predict(&ambig_feats);
        assert!(
            p_ambig < 0.85,
            "expected low confidence for ambiguous pair, got {p_ambig}"
        );

        // Model round-trips cleanly through JSON and `ClassifierJudge::judge`.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("model.json");
        model.save(&path).unwrap();
        let judge = ClassifierJudge::new(Some(path.to_str().unwrap()), Some(0.85), None);
        let ctx = JudgeContext::new(Ontology::parse(EXAMPLE_ONTOLOGY).unwrap(), EXAMPLE_ONTOLOGY);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(judge.available()), Availability::Ready);
        let verdicts = rt
            .block_on(judge.judge(
                &[
                    make_view(
                        "q1",
                        "Procedure",
                        "Concept",
                        &["schema_gap:depends_on", "adamic_adar:0.90"],
                    ),
                    make_view("q3", "Concept", "Concept", &[]),
                ],
                &ctx,
            ))
            .unwrap();
        assert_eq!(verdicts[0].decision, Decision::Accept);
        assert_eq!(verdicts[0].rel, "depends_on");
        assert_eq!(verdicts[1].decision, Decision::Unsure);
    }
}
