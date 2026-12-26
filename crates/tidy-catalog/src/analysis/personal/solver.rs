use super::*;

const PRIOR: [f64; 3] = [0.6, 0.3, 0.1];
/// Full-batch deterministic Nesterov updates. No shuffling or random initialization.
pub const ALGORITHM: &str = "event-logistic-v1/nag128/eps1e-9/dev-top1/1,0.1,0.01";
const LAMBDAS: [f64; 3] = [1.0, 0.1, 0.01];

/// Store model coefficients as IEEE bits in the private local payload. A
/// decimal JSON round trip can otherwise flip a tie at the score boundary.
mod exact {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(values: &[f64], s: S) -> Result<S::Ok, S::Error> {
        values
            .iter()
            .map(|x| x.to_bits())
            .collect::<Vec<_>>()
            .serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f64>, D::Error> {
        Ok(Vec::<u64>::deserialize(d)?
            .into_iter()
            .map(f64::from_bits)
            .collect())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub algorithm: String,
    #[serde(with = "exact")]
    pub weights: Vec<f64>,
    pub contract: Option<String>,
    pub data_digest: String,
    pub dev_digest: String,
    pub model_digest: String,
    pub lambda: f64,
    pub dev_error: f64,
    pub dev_groups: usize,
    pub dev_events: usize,
    pub dev_missing: usize,
}

impl Model {
    fn checksum(&self) -> Result<String> {
        let bits = self.weights.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        Ok(digest(&serde_json::to_vec(&(
            &self.algorithm,
            &self.data_digest,
            &self.dev_digest,
            &self.contract,
            bits,
            self.lambda,
            (self.dev_error * 1e9).round() as u64,
            self.dev_groups,
            self.dev_events,
            self.dev_missing,
        ))?))
    }

    /// Verify a persisted candidate before displaying, activating or using it.
    pub fn valid(&self) -> bool {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        self.algorithm == ALGORITHM
            && self.contract.as_deref().is_none_or(hash)
            && hash(&self.data_digest)
            && hash(&self.dev_digest)
            && self.weights.len() == dimensions(self.contract.is_some())
            && self.weights.iter().all(|x| x.is_finite() && x.abs() < 16.)
            && LAMBDAS.contains(&self.lambda)
            && (0.0..=1.0).contains(&self.dev_error)
            && (1..=self.dev_groups).contains(&self.dev_events)
            && self.checksum().is_ok_and(|s| s == self.model_digest)
    }

    /// Same 0–100 scale and rounding as the rule score. A semantic model never
    /// scores a partial input or quietly substitutes a different provider.
    pub fn score(&self, factors: [f64; 3], embedding: Option<&Embedding>) -> Option<f64> {
        let embedding = match self.contract.as_deref() {
            None => None,
            Some(contract) => Some(embedding.filter(|x| x.contract() == contract)?),
        };
        let x = Input::new(factors, embedding)?;
        (x.values.len() == self.weights.len()).then(|| score(&self.weights, &x))
    }
}

fn dimensions(semantic: bool) -> usize {
    3 + if semantic { semantic::DIMENSIONS } else { 0 }
}

fn score(w: &[f64], x: &Input) -> f64 {
    let delta = w
        .iter()
        .zip(&x.values)
        .enumerate()
        .map(|(i, (w, x))| w * (x - if i < 3 { 0.5 } else { 0.0 }))
        .sum::<f64>();
    ((0.5 + delta).clamp(0., 1.) * 1000.).round() / 10.
}

fn solve(data: &Dataset, lambda: f64, cancelled: &impl Fn() -> bool) -> Result<Vec<f64>> {
    let mut counts = HashMap::new();
    for pair in &data.pairs {
        *counts.entry(&pair.event).or_insert(0_usize) += 1;
    }
    let samples = data
        .pairs
        .iter()
        .map(|pair| {
            let mass = 1. / (counts.len() as f64 * counts[&pair.event] as f64);
            (&pair.delta, mass)
        })
        .collect::<Vec<_>>();
    let mut prior = PRIOR.to_vec();
    prior.resize(dimensions(data.contract.is_some()), 0.);
    let mut w = prior.clone();
    let mut lookahead = prior.clone();
    let mut gradient = prior.clone();
    // Hessian of a pair is bounded by ||delta||² / 4. Three [0,1]
    // factors and two unit vectors give ||delta||² <= 3 + 4.0004.
    let mu = 2. * lambda;
    let lipschitz = mu + if data.contract.is_some() { 1.751 } else { 0.75 };
    let momentum = (lipschitz.sqrt() - mu.sqrt()) / (lipschitz.sqrt() + mu.sqrt());
    for _ in 0..128 {
        ensure!(!cancelled(), "已取消个人模型训练");
        for i in 0..gradient.len() {
            gradient[i] = mu * (lookahead[i] - prior[i]);
        }
        for (delta, mass) in &samples {
            let z = lookahead
                .iter()
                .zip(delta.iter())
                .map(|(a, b)| a * b)
                .sum::<f64>();
            let slope = mass / (1. + z.exp());
            for (g, d) in gradient.iter_mut().zip(delta.iter()) {
                *g -= slope * d;
            }
        }
        if gradient.iter().all(|g| g.abs() < 1e-9) {
            return Ok(lookahead);
        }
        for i in 0..w.len() {
            let next = lookahead[i] - gradient[i] / lipschitz;
            lookahead[i] = next + momentum * (next - w[i]);
            w[i] = next;
        }
    }
    Ok(w)
}

fn error_rate(w: &[f64], groups: &[&DevGroup]) -> (f64, usize) {
    let mut errors = BTreeMap::new();
    for group in groups {
        let best = group
            .members
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((i, score(w, m.as_ref()?))))
            .max_by(|(i, a), (j, b)| a.total_cmp(b).then_with(|| j.cmp(i)));
        let (miss, total) = errors.entry(&group.event).or_insert((0_usize, 0_usize));
        *total += 1;
        *miss += usize::from(best.map(|(i, _)| i) != Some(group.winner));
    }
    let sum = errors
        .values()
        .map(|(m, n)| *m as f64 / *n as f64)
        .sum::<f64>();
    (sum / errors.len() as f64, errors.len())
}

pub(in crate::analysis) fn fit(
    data: &Dataset,
    dev: &[DevGroup],
    cancelled: &impl Fn() -> bool,
) -> Result<Model> {
    ensure!(
        data.stats.need_events == 0 && data.stats.need_pairs == 0,
        "训练样本不足"
    );
    let mut complete = vec![];
    for group in dev {
        ensure!(group.winner < group.members.len(), "开发组首选无效");
        for member in group.members.iter().flatten() {
            ensure!(member.contract == data.contract, "训练与开发特征契约不一致");
        }
        if group.members.len() >= 2 && group.members.iter().all(Option::is_some) {
            complete.push(group);
        }
    }
    ensure!(
        !complete.is_empty(),
        "至少需要一个有明确首选且特征完整的开发组"
    );
    let mut model = Model {
        algorithm: ALGORITHM.to_owned(),
        weights: vec![],
        contract: data.contract.clone(),
        data_digest: data.digest.clone(),
        dev_digest: digest(&serde_json::to_vec(dev)?),
        model_digest: String::new(),
        lambda: 0.,
        dev_error: f64::INFINITY,
        dev_groups: complete.len(),
        dev_events: 0,
        dev_missing: dev.len() - complete.len(),
    };
    // Frozen grid, stronger regularization wins a tie. The tuning loss is
    // event-macro top-1 error on complete dev groups only. The separate final
    // comparison must include missing scores, splits and fallbacks.
    for lambda in LAMBDAS {
        let weights = solve(data, lambda, cancelled)?;
        let (error, events) = error_rate(&weights, &complete);
        if error < model.dev_error {
            model.weights = weights;
            model.lambda = lambda;
            model.dev_error = error;
            model.dev_events = events;
        }
    }
    ensure!(!cancelled(), "已取消个人模型训练");
    model.model_digest = model.checksum()?;
    ensure!(model.valid(), "个人模型数值异常");
    Ok(model)
}
