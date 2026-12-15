// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
#![expect(
    clippy::expect_used,
    reason = "A failed fixture should fail the test immediately."
)]

//! Acceptance tests for #7054: the 27 unit-interval float fields are `Fraction` types, so an
//! out-of-range or non-finite value is rejected while the config is deserialized.
//!
//! Each case deserializes the owning struct from a TOML table holding only the field under test.
//! A control value in range must load (proves the fixture is otherwise valid); every bad value
//! must fail with the `Fraction` error text (`must be a finite number in <interval>`).

use serde::de::DeserializeOwned;
use zeph_config::Config;

/// Which end points of `[0, 1]` a field accepts.
#[derive(Clone, Copy)]
enum Interval {
    Closed,
    UpperClosed,
    Open,
}

impl Interval {
    fn bad(self) -> &'static [&'static str] {
        match self {
            Self::Closed => &["-0.1", "1.1", "nan", "inf"],
            Self::UpperClosed => &["0.0", "-0.1", "1.1", "nan"],
            Self::Open => &["0.0", "1.0", "1.1", "nan"],
        }
    }

    fn good(self) -> &'static [&'static str] {
        match self {
            Self::Closed => &["0.0", "0.5", "1.0"],
            Self::UpperClosed => &["0.5", "1.0"],
            Self::Open => &["0.5"],
        }
    }
}

fn check<T: DeserializeOwned>(base: &str, key: &str, interval: Interval) {
    for v in interval.good() {
        toml::from_str::<T>(&format!("{base}\n{key} = {v}"))
            .unwrap_or_else(|e| panic!("{key} = {v} must load: {e}"));
    }
    for v in interval.bad() {
        let err = match toml::from_str::<T>(&format!("{base}\n{key} = {v}")) {
            Ok(_) => panic!("{key} = {v} must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("must be a finite number in"),
            "{key} = {v}: wrong error: {err}"
        );
    }
}

macro_rules! fraction_field {
    ($name:ident, $ty:ty, $key:literal, $interval:expr) => {
        #[test]
        fn $name() {
            check::<$ty>("", $key, $interval);
        }
    };
}

use Interval::{Closed, Open, UpperClosed};

fraction_field!(
    skills_bm25_alpha,
    zeph_config::SkillsConfig,
    "bm25_alpha",
    Closed
);
fraction_field!(
    skills_support_similarity_threshold,
    zeph_config::SkillsConfig,
    "support_similarity_threshold",
    Closed
);
fraction_field!(
    forgetting_floor,
    zeph_config::ForgettingConfig,
    "forgetting_floor",
    Closed
);
#[test]
fn compression_high_density_budget() {
    check::<zeph_config::CompressionConfig>(
        "strategy = \"reactive\"\nfocus_scorer_provider = \"\"",
        "high_density_budget",
        Closed,
    );
}
#[test]
fn compression_low_density_budget() {
    check::<zeph_config::CompressionConfig>(
        "strategy = \"reactive\"\nfocus_scorer_provider = \"\"",
        "low_density_budget",
        Closed,
    );
}
fraction_field!(
    spreading_seed_structural_weight,
    zeph_config::memory::SpreadingActivationConfig,
    "seed_structural_weight",
    Closed
);
fraction_field!(
    retrieval_query_bias_profile_weight,
    zeph_config::RetrievalConfig,
    "query_bias_profile_weight",
    Closed
);
fraction_field!(
    store_routing_confidence_threshold,
    zeph_config::StoreRoutingConfig,
    "confidence_threshold",
    Closed
);
fraction_field!(
    plugin_reputation_similarity_threshold,
    zeph_config::ReputationConfig,
    "similarity_threshold",
    Closed
);
fraction_field!(
    asi_coherence_threshold,
    zeph_config::providers::AsiConfig,
    "coherence_threshold",
    Closed
);
fraction_field!(
    quality_min_evidence,
    zeph_config::QualityConfig,
    "min_evidence",
    Closed
);
fraction_field!(
    trajectory_subagent_inheritance_factor,
    zeph_config::TrajectorySentinelConfig,
    "subagent_inheritance_factor",
    Closed
);
fraction_field!(
    speculative_confidence_threshold,
    zeph_config::tools::SpeculativeConfig,
    "confidence_threshold",
    Closed
);
fraction_field!(
    fidelity_full_threshold,
    zeph_config::FidelityConfig,
    "full_threshold",
    Closed
);
fraction_field!(
    fidelity_compressed_threshold,
    zeph_config::FidelityConfig,
    "compressed_threshold",
    Closed
);
fraction_field!(
    orchestration_cascade_failure_threshold,
    zeph_config::OrchestrationConfig,
    "cascade_failure_threshold",
    UpperClosed
);
fraction_field!(
    forgetting_decay_rate,
    zeph_config::ForgettingConfig,
    "decay_rate",
    Open
);
fraction_field!(
    router_reputation_weight,
    zeph_config::providers::ReputationConfig,
    "weight",
    Closed
);
fraction_field!(
    cascade_quality_threshold,
    zeph_config::CascadeConfig,
    "quality_threshold",
    Closed
);
fraction_field!(
    tafc_complexity_threshold,
    zeph_config::tools::TafcConfig,
    "complexity_threshold",
    Closed
);
fraction_field!(
    semantic_importance_weight,
    zeph_config::SemanticConfig,
    "importance_weight",
    Closed
);
fraction_field!(
    router_reputation_decay_factor,
    zeph_config::providers::ReputationConfig,
    "decay_factor",
    UpperClosed
);
fraction_field!(
    condense_threshold,
    zeph_config::session::CondenseConfig,
    "threshold",
    UpperClosed
);
fraction_field!(
    candle_generation_top_p,
    zeph_config::GenerationParams,
    "top_p",
    UpperClosed
);

/// Fields whose exact interval the consumer decides; values outside `[0, 1]` and NaN must be
/// rejected whichever interval is chosen.
fn check_outside_unit_range<T: DeserializeOwned>(key: &str) {
    for v in ["-0.5", "1.5", "nan"] {
        let err = match toml::from_str::<T>(&format!("{key} = {v}")) {
            Ok(_) => panic!("{key} = {v} must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("must be a finite number in"),
            "{key} = {v}: wrong error: {err}"
        );
    }
}

#[test]
fn anomaly_error_threshold() {
    check_outside_unit_range::<zeph_config::tools::AnomalyConfig>("error_threshold");
}

#[test]
fn anomaly_critical_threshold() {
    check_outside_unit_range::<zeph_config::tools::AnomalyConfig>("critical_threshold");
}

#[test]
fn embedding_guard_ema_floor() {
    check_outside_unit_range::<zeph_config::EmbeddingGuardConfig>("ema_floor");
}

// Hot-reload loads the file through `Config`; a failed load makes the reloader keep the
// previous config, so the load itself must reject out-of-range values.

fn merge(base: &mut toml::Table, overlay: toml::Table) {
    for (k, v) in overlay {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

fn parse(overlay: &str) -> Result<Config, toml::de::Error> {
    let mut base = toml::Table::try_from(Config::default()).expect("serialize default");
    merge(
        &mut base,
        toml::from_str(overlay).expect("overlay is valid toml"),
    );
    base.try_into()
}

#[test]
fn config_load_rejects_out_of_range_bm25_alpha_with_fraction_error() {
    let err = parse("[skills]\nbm25_alpha = 1.5\n").expect_err("1.5 is out of range");
    assert!(
        err.to_string().contains("must be a finite number in"),
        "{err}"
    );
}

#[test]
fn config_load_rejects_nan_retrieval_weight() {
    let err = parse("[memory.retrieval]\nquery_bias_profile_weight = nan\n")
        .expect_err("nan is not a fraction");
    assert!(
        err.to_string().contains("must be a finite number in"),
        "{err}"
    );
}

#[test]
fn config_load_accepts_in_range_values_and_defaults() {
    assert!(parse("[skills]\nbm25_alpha = 0.25\n").is_ok());
    assert!(parse("").is_ok());
}
