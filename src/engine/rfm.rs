//! RFM (Recency-Frequency-Monetary) calculation engine

use crate::Result;
#[cfg(test)]
use chrono::Duration;
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rayon::prelude::*;
use std::collections::HashMap;

/// Decay function for RFM weighting
#[derive(Clone, Debug, Copy)]
pub enum DecayFunction {
    Linear,
    Exponential,
    Inverse,
}

impl std::fmt::Display for DecayFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecayFunction::Linear => write!(f, "linear"),
            DecayFunction::Exponential => write!(f, "exponential"),
            DecayFunction::Inverse => write!(f, "inverse"),
        }
    }
}

/// Scoring method for RFM
#[derive(Clone, Debug, Copy)]
pub enum ScoringMethod {
    Quintile,   // 1-5 scale
    Decile,     // 1-10 scale
    Percentile, // 0-100 scale
}

/// RFM configuration
#[derive(Clone, Debug)]
pub struct RFMConfig {
    pub recency_window_days: u32,
    pub frequency_threshold: usize,
    pub monetary_threshold: f64,
    pub decay_function: DecayFunction,
    pub decay_half_life_days: u32,
    pub scoring_method: ScoringMethod,
}

impl Default for RFMConfig {
    fn default() -> Self {
        Self {
            recency_window_days: 90,
            frequency_threshold: 1,
            monetary_threshold: 0.0,
            decay_function: DecayFunction::Linear,
            decay_half_life_days: 30,
            scoring_method: ScoringMethod::Quintile,
        }
    }
}

/// RFM score for a single customer
#[derive(Clone, Debug)]
pub struct RFMScore {
    pub customer_id: String,
    pub recency: f64,
    pub frequency: f64,
    pub monetary: f64,
    pub recency_score: u32,
    pub frequency_score: u32,
    pub monetary_score: u32,
    pub rfm_segment: String,
}

impl RFMScore {
    pub fn rfm_rank(&self) -> String {
        format!(
            "{}{}{}",
            self.recency_score, self.frequency_score, self.monetary_score
        )
    }
}

/// Calculate RFM scores from transaction data.
///
/// `n_jobs` controls the size of the scoped rayon thread pool the parallel
/// per-customer computation below runs under (same convention as
/// `clustering::kmeans`/`kprototypes`, see
/// `crate::engine::clustering::build_thread_pool`): `<= 0` uses rayon's
/// default (all cores), `> 0` caps the pool at that many threads. Pass `-1`
/// to preserve the historical "all cores" behavior.
pub fn calculate_rfm(
    transactions: Vec<Transaction>,
    config: &RFMConfig,
    n_jobs: i32,
) -> Result<Vec<RFMScore>> {
    if transactions.is_empty() {
        return Ok(vec![]);
    }

    // Group transactions by customer
    let mut customer_data: HashMap<String, Vec<Transaction>> = HashMap::new();
    for tx in transactions {
        customer_data
            .entry(tx.customer_id.clone())
            .or_default()
            .push(tx);
    }

    let reference_date = Utc::now();

    // Per-customer RFM computation is independent across customers, so for
    // datasets with many distinct customers this is a straightforward
    // rayon parallel map/filter over the grouped transaction lists. Run it
    // inside a scoped pool sized per `n_jobs` rather than rayon's
    // process-global pool.
    let pool = crate::engine::clustering::build_thread_pool(n_jobs)?;
    // A customer whose transactions cannot be scored is an input error, not
    // a row to drop: silently skipping it (or scoring it as zero) would make
    // the downstream segment wrong without any signal.
    let mut scores: Vec<RFMScore> = pool.install(|| {
        customer_data
            .into_par_iter()
            .map(|(customer_id, txs)| {
                calculate_customer_rfm(&customer_id, &txs, &reference_date, config)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    // Apply scoring
    apply_scoring(&mut scores, config.scoring_method)?;

    // Add segment classification
    classify_segments(&mut scores, config.scoring_method)?;

    Ok(scores)
}

fn calculate_customer_rfm(
    customer_id: &str,
    transactions: &[Transaction],
    reference_date: &DateTime<Utc>,
    config: &RFMConfig,
) -> Result<RFMScore> {
    let mut latest_date: Option<DateTime<Utc>> = None;
    let mut frequency = 0;
    let mut monetary = 0.0;

    for tx in transactions {
        let tx_datetime = parse_transaction_date(&tx.date).ok_or_else(|| {
            crate::ClusterAudienceKitError::InvalidConfig(format!(
                "customer '{}': unparseable transaction date '{}' (expected RFC 3339, \
                 'YYYY-MM-DD', or 'YYYY-MM-DD HH:MM:SS'; naive values are read as UTC)",
                customer_id, tx.date
            ))
        })?;

        // Update latest date
        if latest_date.is_none() || tx_datetime > latest_date.unwrap() {
            latest_date = Some(tx_datetime);
        }

        // Count frequency and sum monetary
        frequency += 1;
        monetary += tx.amount;
    }

    // Calculate recency in days
    let recency = if let Some(latest) = latest_date {
        let days_since = (*reference_date - latest).num_days() as f64;
        apply_decay_function(
            days_since,
            config.decay_function,
            config.decay_half_life_days,
        )
    } else {
        0.0
    };

    Ok(RFMScore {
        customer_id: customer_id.to_string(),
        recency,
        frequency: frequency as f64,
        monetary,
        recency_score: 0,
        frequency_score: 0,
        monetary_score: 0,
        rfm_segment: String::new(),
    })
}

/// Parse a transaction timestamp.
///
/// Accepts RFC 3339 (`2026-11-01T10:00:00Z`), a plain date (`2026-11-01`),
/// and naive datetimes (`2026-11-01 10:00:00`, `2026-11-01T10:00:00`).
/// Values without an offset are interpreted as UTC.
pub fn parse_transaction_date(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, fmt) {
            return Some(naive.and_utc());
        }
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc())
}

/// The RFM segments produced by [`calculate_rfm`], as
/// `(sql_export_key, display_name)`. The SQL exporter derives its warehouse
/// predicates for these keys from [`segment_for_scores`], so an exported
/// segment selects exactly the customers `calculate_rfm` labelled with it.
pub const CLASSIFIER_SEGMENTS: [(&str, &str); 8] = [
    ("Champions", "Champions"),
    ("LoyalCustomers", "Loyal Customers"),
    ("PotentialLoyalists", "Potential Loyalists"),
    ("AtRisk", "At Risk"),
    ("VIP", "VIP"),
    ("NeedAttention", "Need Attention"),
    ("Promising", "Promising"),
    ("Lost", "Lost"),
];

/// Segment name for a set of 1-5 R/F/M scores. Single source of truth for
/// both in-memory classification and SQL export.
pub fn segment_for_scores(r: u32, f: u32, m: u32) -> &'static str {
    match (r >= 4, f >= 4, m >= 4) {
        (true, true, true) => "Champions",
        (true, true, false) => "Loyal Customers",
        (true, false, true) => "Potential Loyalists",
        (true, false, false) => "At Risk",
        (false, true, true) => "VIP",
        (false, true, false) => "Need Attention",
        (false, false, true) => "Promising",
        (false, false, false) => "Lost",
    }
}

fn apply_decay_function(days: f64, decay: DecayFunction, half_life: u32) -> f64 {
    match decay {
        DecayFunction::Linear => {
            // Linear decay: higher recency (fewer days) = higher score
            let max_days = (half_life * 3) as f64;
            ((max_days - days) / max_days).clamp(0.0, 1.0)
        }
        DecayFunction::Exponential => {
            // Exponential decay with half-life
            let half_life_f = half_life as f64;
            (2.0_f64).powf(-days / half_life_f).min(1.0)
        }
        DecayFunction::Inverse => {
            // Inverse decay: 1 / (1 + days)
            1.0 / (1.0 + days / (half_life as f64))
        }
    }
}

fn apply_scoring(scores: &mut [RFMScore], method: ScoringMethod) -> Result<()> {
    if scores.is_empty() {
        return Ok(());
    }

    // Sort and score each dimension
    score_dimension(scores, method, |s| s.recency, |s| &mut s.recency_score)?;
    score_dimension(scores, method, |s| s.frequency, |s| &mut s.frequency_score)?;
    score_dimension(scores, method, |s| s.monetary, |s| &mut s.monetary_score)?;

    Ok(())
}

fn score_dimension<F, G>(
    scores: &mut [RFMScore],
    method: ScoringMethod,
    getter: F,
    setter: G,
) -> Result<()>
where
    F: Fn(&RFMScore) -> f64,
    G: Fn(&mut RFMScore) -> &mut u32,
{
    // Best first, and in a fixed order between equals.
    scores.sort_by(|a, b| {
        rankable(getter(b))
            .total_cmp(&rankable(getter(a)))
            .then_with(|| a.customer_id.cmp(&b.customer_id))
    });

    let total = scores.len();
    let mut start = 0;
    while start < total {
        let value = rankable(getter(&scores[start]));
        let tied = scores[start..]
            .iter()
            .take_while(|s| rankable(getter(s)) == value)
            .count();
        // Share of customers this group is better than, counting its own
        // members as half, so that equal values always score the same.
        let worse = (total - start - tied) as f64;
        let standing = (worse + tied as f64 / 2.0) / total as f64;
        let rank = match method {
            ScoringMethod::Quintile => ((standing * 5.0) as u32 + 1).min(5),
            ScoringMethod::Decile => ((standing * 10.0) as u32 + 1).min(10),
            ScoringMethod::Percentile => (standing * 100.0) as u32,
        };
        for score in &mut scores[start..start + tied] {
            *setter(score) = rank;
        }
        start += tied;
    }

    Ok(())
}

/// A value that is not a number ranks last instead of first, and `-0.0`
/// equals `0.0`.
fn rankable(value: f64) -> f64 {
    if value.is_nan() {
        f64::NEG_INFINITY
    } else {
        value + 0.0
    }
}

/// Lowest score that counts as "high": the top 40% on every scale.
fn high_score(method: ScoringMethod) -> u32 {
    match method {
        ScoringMethod::Quintile => 4,
        ScoringMethod::Decile => 7,
        ScoringMethod::Percentile => 60,
    }
}

fn classify_segments(scores: &mut [RFMScore], method: ScoringMethod) -> Result<()> {
    let high = high_score(method);
    // `segment_for_scores` takes 1-5 scores and only asks whether each is high.
    let on_five = |score: u32| if score >= high { 5 } else { 1 };
    for score in scores {
        score.rfm_segment = segment_for_scores(
            on_five(score.recency_score),
            on_five(score.frequency_score),
            on_five(score.monetary_score),
        )
        .to_string();
    }

    Ok(())
}

/// Normalize RFM scores to [0, 1]
pub fn normalize_rfm(scores: &mut [RFMScore]) -> Result<()> {
    if scores.is_empty() {
        return Ok(());
    }

    // Find min/max for each dimension
    let mut min_r = f64::MAX;
    let mut max_r = f64::MIN;
    let mut min_f = f64::MAX;
    let mut max_f = f64::MIN;
    let mut min_m = f64::MAX;
    let mut max_m = f64::MIN;

    for score in scores.iter() {
        min_r = min_r.min(score.recency);
        max_r = max_r.max(score.recency);
        min_f = min_f.min(score.frequency);
        max_f = max_f.max(score.frequency);
        min_m = min_m.min(score.monetary);
        max_m = max_m.max(score.monetary);
    }

    let range_r = max_r - min_r;
    let range_f = max_f - min_f;
    let range_m = max_m - min_m;

    // Normalize each score
    for score in scores.iter_mut() {
        score.recency = if range_r > 0.0 {
            (score.recency - min_r) / range_r
        } else {
            0.5
        };

        score.frequency = if range_f > 0.0 {
            (score.frequency - min_f) / range_f
        } else {
            0.5
        };

        score.monetary = if range_m > 0.0 {
            (score.monetary - min_m) / range_m
        } else {
            0.5
        };
    }

    Ok(())
}

/// Transaction data
#[derive(Clone, Debug)]
pub struct Transaction {
    pub customer_id: String,
    pub date: String, // ISO 8601 date string
    pub amount: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_dates_naive_datetimes_and_rfc3339() {
        for value in [
            "2026-11-01",
            "2026-11-01 10:30:00",
            "2026-11-01T10:30:00",
            "2026-11-01T10:30:00Z",
            "2026-11-01T10:30:00+05:30",
        ] {
            assert!(parse_transaction_date(value).is_some(), "{value}");
        }
        assert!(parse_transaction_date("01/11/2026").is_none());
    }

    #[test]
    fn plain_dates_are_scored_not_silently_zeroed() {
        let tx = vec![
            Transaction {
                customer_id: "a".into(),
                date: "2026-11-01".into(),
                amount: 10.0,
            },
            Transaction {
                customer_id: "a".into(),
                date: "2026-11-02".into(),
                amount: 5.0,
            },
        ];
        let scores = calculate_rfm(tx, &RFMConfig::default(), 1).unwrap();
        assert_eq!(scores[0].frequency, 2.0);
        assert_eq!(scores[0].monetary, 15.0);
    }

    #[test]
    fn unparseable_dates_fail_loudly() {
        let tx = vec![Transaction {
            customer_id: "a".into(),
            date: "yesterday".into(),
            amount: 1.0,
        }];
        let err = calculate_rfm(tx, &RFMConfig::default(), 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unparseable transaction date"), "{err}");
    }

    #[test]
    fn test_decay_function_display() {
        assert_eq!(DecayFunction::Linear.to_string(), "linear");
        assert_eq!(DecayFunction::Exponential.to_string(), "exponential");
        assert_eq!(DecayFunction::Inverse.to_string(), "inverse");
    }

    #[test]
    fn test_rfm_config_default() {
        let config = RFMConfig::default();
        assert_eq!(config.recency_window_days, 90);
        assert_eq!(config.frequency_threshold, 1);
        assert_eq!(config.monetary_threshold, 0.0);
    }

    #[test]
    fn test_linear_decay() {
        let score = apply_decay_function(10.0, DecayFunction::Linear, 30);
        assert!(score > 0.0);
        assert!(score <= 1.0);
    }

    #[test]
    fn test_exponential_decay() {
        let score = apply_decay_function(10.0, DecayFunction::Exponential, 30);
        assert!(score > 0.0);
        assert!(score <= 1.0);
    }

    #[test]
    fn test_inverse_decay() {
        let score = apply_decay_function(10.0, DecayFunction::Inverse, 30);
        assert!(score > 0.0);
        assert!(score <= 1.0);
    }

    #[test]
    fn test_calculate_rfm() {
        let transactions = vec![
            Transaction {
                customer_id: "cust1".to_string(),
                date: Utc::now().to_rfc3339(),
                amount: 100.0,
            },
            Transaction {
                customer_id: "cust1".to_string(),
                date: (Utc::now() - Duration::days(10)).to_rfc3339(),
                amount: 50.0,
            },
        ];

        let config = RFMConfig::default();
        let scores = calculate_rfm(transactions, &config, -1).unwrap();

        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].customer_id, "cust1");
        assert_eq!(scores[0].frequency, 2.0);
        assert_eq!(scores[0].monetary, 150.0);
    }

    #[test]
    fn test_calculate_rfm_n_jobs_does_not_affect_correctness() {
        // n_jobs only sizes the scoped rayon pool the per-customer
        // computation runs under -- results (aside from scoring/ranking,
        // which is deterministic given the same input) must be the same
        // regardless of thread count.
        let transactions = vec![
            Transaction {
                customer_id: "cust1".to_string(),
                date: Utc::now().to_rfc3339(),
                amount: 100.0,
            },
            Transaction {
                customer_id: "cust2".to_string(),
                date: (Utc::now() - Duration::days(5)).to_rfc3339(),
                amount: 200.0,
            },
        ];

        let config = RFMConfig::default();
        let mut single_threaded = calculate_rfm(transactions.clone(), &config, 1).unwrap();
        let mut two_threads = calculate_rfm(transactions, &config, 2).unwrap();

        single_threaded.sort_by(|a, b| a.customer_id.cmp(&b.customer_id));
        two_threads.sort_by(|a, b| a.customer_id.cmp(&b.customer_id));

        assert_eq!(single_threaded.len(), 2);
        assert_eq!(single_threaded.len(), two_threads.len());
        for (a, b) in single_threaded.iter().zip(two_threads.iter()) {
            assert_eq!(a.customer_id, b.customer_id);
            assert_eq!(a.frequency, b.frequency);
            assert_eq!(a.monetary, b.monetary);
            assert_eq!(a.rfm_rank(), b.rfm_rank());
        }
    }

    #[test]
    fn test_rfm_scoring() {
        let mut scores = vec![
            RFMScore {
                customer_id: "c1".to_string(),
                recency: 0.9,
                frequency: 10.0,
                monetary: 1000.0,
                recency_score: 0,
                frequency_score: 0,
                monetary_score: 0,
                rfm_segment: String::new(),
            },
            RFMScore {
                customer_id: "c2".to_string(),
                recency: 0.5,
                frequency: 5.0,
                monetary: 500.0,
                recency_score: 0,
                frequency_score: 0,
                monetary_score: 0,
                rfm_segment: String::new(),
            },
        ];

        apply_scoring(&mut scores, ScoringMethod::Quintile).unwrap();

        assert!(scores[0].recency_score > 0);
        assert!(scores[0].frequency_score > 0);
        assert!(scores[0].monetary_score > 0);
    }

    /// `n` customers, c00 the best on every axis and the rest in order.
    fn ranked(n: usize, method: ScoringMethod) -> Vec<RFMScore> {
        let transactions = (0..n)
            .flat_map(|i| {
                (0..n - i).map(move |_| Transaction {
                    customer_id: format!("c{i:02}"),
                    date: (Utc::now() - Duration::days(i as i64)).to_rfc3339(),
                    amount: 100.0,
                })
            })
            .collect();
        let config = RFMConfig {
            scoring_method: method,
            ..RFMConfig::default()
        };
        let mut scores = calculate_rfm(transactions, &config, 1).unwrap();
        scores.sort_by(|a, b| a.customer_id.cmp(&b.customer_id));
        scores
    }

    #[test]
    fn better_customers_score_higher() {
        let scores = ranked(10, ScoringMethod::Quintile);
        for get in [
            |s: &RFMScore| s.recency_score,
            |s: &RFMScore| s.frequency_score,
            |s: &RFMScore| s.monetary_score,
        ] {
            let got: Vec<u32> = scores.iter().map(get).collect();
            assert_eq!(got, [5, 5, 4, 4, 3, 3, 2, 2, 1, 1]);
        }
        assert_eq!(scores[0].rfm_segment, "Champions");
        assert_eq!(scores[9].rfm_segment, "Lost");
    }

    #[test]
    fn every_scale_gives_the_same_segments() {
        for method in [
            ScoringMethod::Quintile,
            ScoringMethod::Decile,
            ScoringMethod::Percentile,
        ] {
            let scores = ranked(20, method);
            let champions = scores
                .iter()
                .filter(|s| s.rfm_segment == "Champions")
                .count();
            assert_eq!(champions, 8, "{method:?}: the top 40%");
            assert!(scores[..8].iter().all(|s| s.rfm_segment == "Champions"));
            assert!(scores[8..].iter().all(|s| s.rfm_segment == "Lost"));
        }
    }

    #[test]
    fn equal_customers_score_the_same() {
        let date = Utc::now().to_rfc3339();
        let transactions = (0..10)
            .map(|i| Transaction {
                customer_id: format!("c{i}"),
                date: date.clone(),
                amount: 20.0,
            })
            .collect();
        let scores = calculate_rfm(transactions, &RFMConfig::default(), 1).unwrap();
        assert!(scores.iter().all(|s| s.rfm_rank() == "333"));
    }

    #[test]
    fn test_segment_classification() {
        let mut scores = vec![RFMScore {
            customer_id: "c1".to_string(),
            recency: 0.9,
            frequency: 10.0,
            monetary: 1000.0,
            recency_score: 5,
            frequency_score: 5,
            monetary_score: 5,
            rfm_segment: String::new(),
        }];

        classify_segments(&mut scores, ScoringMethod::Quintile).unwrap();
        assert_eq!(scores[0].rfm_segment, "Champions");
    }

    #[test]
    fn test_normalize_rfm() {
        let mut scores = vec![
            RFMScore {
                customer_id: "c1".to_string(),
                recency: 100.0,
                frequency: 50.0,
                monetary: 5000.0,
                recency_score: 0,
                frequency_score: 0,
                monetary_score: 0,
                rfm_segment: String::new(),
            },
            RFMScore {
                customer_id: "c2".to_string(),
                recency: 50.0,
                frequency: 25.0,
                monetary: 2500.0,
                recency_score: 0,
                frequency_score: 0,
                monetary_score: 0,
                rfm_segment: String::new(),
            },
        ];

        normalize_rfm(&mut scores).unwrap();

        for score in &scores {
            assert!(score.recency >= 0.0 && score.recency <= 1.0);
            assert!(score.frequency >= 0.0 && score.frequency <= 1.0);
            assert!(score.monetary >= 0.0 && score.monetary <= 1.0);
        }
    }
}
