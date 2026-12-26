// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::bootstrap::{
    create_named_provider, create_provider, load_config_or_default, parse_vault_args,
    resolve_config_path,
};
use zeph_bench::{
    BenchCommand, BenchMemoryParams, BenchRun, BenchRunner, DatasetRegistry, MemoryMode,
    ResultWriter, RunOptions, RunStatus, SkillStateOptions, SkillStateReport,
    apply_deterministic_overrides,
    baseline::BaselineComparison,
    loaders::{
        AirlineEnv, FramesEvaluator, FramesLoader, GaiaEvaluator, GaiaLoader, LocomoEvaluator,
        LocomoLoader, LongMemEvalEvaluator, LongMemEvalLoader, RetailEnv, Tau2BenchLoader,
        tau2_bench::loader::db_json_path,
    },
    run_skill_state_bench,
};
use zeph_core::config::{Config, SecretResolver as _};
use zeph_llm::any::AnyProvider;

pub(crate) async fn handle_bench_command(
    cmd: &BenchCommand,
    config_path: Option<&std::path::Path>,
    vault_override: Option<&str>,
    vault_key_override: Option<&std::path::Path>,
    vault_path_override: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    match cmd {
        BenchCommand::List => {
            handle_list();
            Ok(())
        }
        BenchCommand::Download { dataset } => handle_download(dataset),
        BenchCommand::Run {
            dataset,
            output,
            data_file,
            scenario,
            provider: provider_name,
            baseline,
            resume,
            no_deterministic,
        } => {
            if *baseline {
                Box::pin(handle_run_baseline(
                    dataset,
                    output,
                    data_file.as_deref(),
                    scenario.as_deref(),
                    provider_name.as_deref(),
                    *resume,
                    *no_deterministic,
                    config_path,
                    vault_override,
                    vault_key_override,
                    vault_path_override,
                ))
                .await
            } else {
                handle_run(
                    dataset,
                    output,
                    data_file.as_deref(),
                    scenario.as_deref(),
                    provider_name.as_deref(),
                    *resume,
                    *no_deterministic,
                    config_path,
                    vault_override,
                    vault_key_override,
                    vault_path_override,
                )
                .await
            }
        }
        BenchCommand::Show { results } => handle_show(results),
        BenchCommand::SkillState {
            output,
            provider,
            embedding_provider,
            repeats,
            skill,
            run_timeout_secs,
        } => {
            let config = load_bench_config(
                config_path,
                vault_override,
                vault_key_override,
                vault_path_override,
            )
            .await?;
            let embedding_name = embedding_provider.as_deref().or(provider.as_deref());
            Box::pin(handle_skill_state(SkillStateOptions {
                provider: bench_provider(provider.as_deref(), &config)?,
                embedding_provider: bench_provider(embedding_name, &config)?,
                embedding_model: embedding_model_name(embedding_name, &config),
                skill_path: skill.clone(),
                output_dir: output.clone(),
                repeats: *repeats,
                run_timeout: std::time::Duration::from_secs(run_timeout_secs.get()),
            }))
            .await
        }
        _ => anyhow::bail!("unknown bench subcommand"),
    }
}

/// Load the user config and resolve its vault secrets. The bench command is dispatched before
/// `AppBuilder` runs, so the vault is initialized here; a missing vault only warns, because a
/// local provider needs no secret.
async fn load_bench_config(
    config_path: Option<&std::path::Path>,
    vault_override: Option<&str>,
    vault_key_override: Option<&std::path::Path>,
    vault_path_override: Option<&std::path::Path>,
) -> anyhow::Result<Config> {
    let path = resolve_config_path(config_path);
    let mut config = load_config_or_default(&path)?;

    let vault_args = parse_vault_args(
        &config,
        vault_override,
        vault_key_override,
        vault_path_override,
    )
    .map_err(|e| anyhow::anyhow!("invalid vault backend: {e}"))?;
    if let Some(vault) = crate::bootstrap::build_vault_provider(&vault_args)
        && let Err(e) = config.resolve_secrets(vault.as_ref()).await
    {
        tracing::warn!("vault secret resolution failed: {e}");
    }
    Ok(config)
}

fn bench_provider(name: Option<&str>, config: &Config) -> anyhow::Result<AnyProvider> {
    match name {
        Some(name) => create_named_provider(name, config)
            .map_err(|e| anyhow::anyhow!("failed to resolve provider '{name}': {e}")),
        None => create_provider(config)
            .map_err(|e| anyhow::anyhow!("failed to create default provider: {e}")),
    }
}

/// The model the named provider embeds with, as recorded in the comparison results.
fn embedding_model_name(provider_name: Option<&str>, config: &Config) -> String {
    let Some(name) = provider_name else {
        return config.llm.effective_embedding_model();
    };
    config
        .llm
        .providers
        .iter()
        .find(|entry| entry.effective_name() == name)
        .and_then(|entry| entry.embedding_model.clone())
        .unwrap_or_else(|| config.llm.embedding_model.clone())
}

async fn handle_skill_state(options: SkillStateOptions) -> anyhow::Result<()> {
    let output = options.output_dir.clone();
    let report = Box::pin(run_skill_state_bench(options)).await?;
    println!("{}", report.summary_markdown());
    println!(
        "Results: {}",
        SkillStateReport::results_path(&output).display()
    );
    println!(
        "Summary: {}",
        SkillStateReport::summary_path(&output).display()
    );
    anyhow::ensure!(
        report.both_arms_completed(),
        "nothing to compare: an arm has no completed run ({} of {} runs completed)",
        report.completed_runs(),
        report.total_runs()
    );
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "handle_run_baseline This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
async fn handle_run_baseline(
    dataset: &str,
    output: &std::path::Path,
    data_file: Option<&std::path::Path>,
    scenario: Option<&str>,
    provider_name: Option<&str>,
    resume: bool,
    no_deterministic: bool,
    config_path: Option<&std::path::Path>,
    vault_override: Option<&str>,
    vault_key_override: Option<&std::path::Path>,
    vault_path_override: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    match dataset {
        "longmemeval" | "locomo" => {}
        "tau2-bench-retail" | "tau2-bench-airline" => {
            anyhow::bail!(
                "--baseline is not supported for tool-driven datasets ({dataset}); \
                 baselines apply only to memory-evaluation datasets (longmemeval, locomo)"
            );
        }
        other => {
            anyhow::bail!(
                "--baseline is supported only for memory-relevant datasets (longmemeval, locomo). \
                 Dataset '{other}' requires tool execution which is not wired in bench mode. \
                 See the issue tracker for tool-executor support."
            );
        }
    }

    let data_path = resolve_data_path(dataset, data_file)?;
    let config = load_bench_config(
        config_path,
        vault_override,
        vault_key_override,
        vault_path_override,
    )
    .await?;

    let raw_provider = bench_provider(provider_name, &config)?;
    let provider = apply_deterministic_overrides(raw_provider, no_deterministic);

    let base_completed_ids = if resume {
        let off_writer = ResultWriter::new(output.join("baseline").join("memory-off"))?;
        off_writer
            .load_existing()?
            .map_or_default(|r| r.completed_ids())
    } else {
        std::collections::HashSet::new()
    };

    let data_dir = output.join("bench-data");
    std::fs::create_dir_all(&data_dir)?;

    let (off_run, off_writer) = run_memory_off_pass(
        dataset,
        &data_path,
        output,
        scenario,
        base_completed_ids,
        provider.clone(),
    )
    .await?;

    let (on_run, on_writer) = run_memory_on_pass(
        dataset,
        &data_path,
        output,
        scenario,
        &data_dir,
        &config.llm.embedding_model.clone(),
        provider,
    )
    .await?;

    let baseline_dir = output.join("baseline");
    std::fs::create_dir_all(&baseline_dir)?;
    let cmp = BaselineComparison::compute(&on_run, &off_run);
    cmp.write_comparison_json(&baseline_dir)?;
    cmp.write_delta_table(&baseline_dir.join("summary.md"))?;

    println!(
        "Baseline complete: aggregate delta = {:+.4}",
        cmp.aggregate_delta
    );
    println!("Off run: {}", off_writer.results_path().display());
    println!("On  run: {}", on_writer.results_path().display());
    println!(
        "Comparison: {}",
        baseline_dir.join("comparison.json").display()
    );
    Ok(())
}

async fn run_memory_off_pass(
    dataset: &str,
    data_path: &std::path::Path,
    output: &std::path::Path,
    scenario: Option<&str>,
    completed_ids: std::collections::HashSet<String>,
    provider: zeph_llm::any::AnyProvider,
) -> anyhow::Result<(BenchRun, ResultWriter)> {
    let dir = output.join("baseline").join("memory-off");
    let writer = ResultWriter::new(&dir)?;
    let opts = RunOptions {
        scenario_filter: scenario.map(ToOwned::to_owned),
        completed_ids,
        memory_mode: MemoryMode::Off,
    };
    let runner = BenchRunner::new(provider);
    let mut run = dispatch_run(&runner, dataset, data_path, opts).await?;
    run.status = RunStatus::Completed;
    run.finished_at = finished_at_now();
    run.run_id = format!("bench-off-{}", baseline_run_id_suffix());
    run.recompute_aggregate();
    writer.write(&run)?;
    println!(
        "Memory-off pass complete: mean score {:.4} ({}/{} exact)",
        run.aggregate.mean_score, run.aggregate.exact_match, run.aggregate.total
    );
    Ok((run, writer))
}

async fn run_memory_on_pass(
    dataset: &str,
    data_path: &std::path::Path,
    output: &std::path::Path,
    scenario: Option<&str>,
    data_dir: &std::path::Path,
    embedding_model: &str,
    provider: zeph_llm::any::AnyProvider,
) -> anyhow::Result<(BenchRun, ResultWriter)> {
    let run_id = format!("bench-on-{}", baseline_run_id_suffix());
    let memory_params = BenchMemoryParams {
        data_dir: data_dir.to_path_buf(),
        embedding_model: embedding_model.to_owned(),
        run_id: run_id.clone(),
        dataset: dataset.to_owned(),
    };
    let dir = output.join("baseline").join("memory-on");
    let writer = ResultWriter::new(&dir)?;
    let opts = RunOptions {
        scenario_filter: scenario.map(ToOwned::to_owned),
        completed_ids: std::collections::HashSet::new(),
        memory_mode: MemoryMode::On,
    };
    let runner = BenchRunner::new(provider).with_memory_params(memory_params);
    let mut run = dispatch_run(&runner, dataset, data_path, opts).await?;
    run.status = RunStatus::Completed;
    run.finished_at = finished_at_now();
    run.run_id = run_id;
    run.recompute_aggregate();
    writer.write(&run)?;
    println!(
        "Memory-on pass complete: mean score {:.4} ({}/{} exact)",
        run.aggregate.mean_score, run.aggregate.exact_match, run.aggregate.total
    );
    Ok((run, writer))
}

/// Generate a short unique suffix for baseline run IDs.
fn baseline_run_id_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{secs:x}-{ns:x}")
}

fn handle_list() {
    let reg = DatasetRegistry::new();
    println!("{:<16} DESCRIPTION", "NAME");
    for ds in reg.list() {
        println!("{:<16} {}", ds.name, ds.description);
    }
}

fn handle_download(dataset: &str) -> anyhow::Result<()> {
    match dataset {
        "tau2-bench" | "tau2-bench-retail" | "tau2-bench-airline" => {
            return download_tau2_bench();
        }
        _ => {}
    }
    let reg = DatasetRegistry::new();
    if reg.get(dataset).is_none() {
        anyhow::bail!(
            "unknown dataset '{dataset}'. Run `zeph bench list` to see available datasets."
        );
    }
    anyhow::bail!(
        "Dataset download is not yet implemented for '{dataset}'. \
         See the dataset URL in `zeph bench list` output for manual download instructions."
    );
}

/// Clone `sierra-research/tau2-bench` and copy the JSON data files for retail and airline.
///
/// Produces:
/// ```text
/// <cache>/zeph-bench/tau2-bench/
/// ├── retail/{tasks.json,db.json,split_tasks.json}
/// └── airline/{tasks.json,db.json,split_tasks.json}
/// ```
///
/// Requires `git` on PATH. No Python execution is needed — tau2-bench stores all
/// task data as pure JSON.
fn download_tau2_bench() -> anyhow::Result<()> {
    let cache = dirs::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("no cache directory found (dirs::cache_dir returned None)"))?
        .join("zeph-bench")
        .join("tau2-bench");

    let repo = cache.join("repo");

    if !repo.exists() {
        // TODO(#6935): clone to `repo.tmp` and rename atomically; current logic skips re-clone
        // on partial state. See critic-tau-bench-v2.md S4.
        let repo_str = repo
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("cache path contains non-UTF8 characters"))?;

        let status = std::process::Command::new("git")
            .args([
                "clone",
                "--depth=1",
                "https://github.com/sierra-research/tau2-bench",
                repo_str,
            ])
            .status()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    anyhow::anyhow!(
                        "git is required for `bench download` but was not found on PATH"
                    )
                } else {
                    anyhow::anyhow!("git clone failed: {e}")
                }
            })?;

        if !status.success() {
            anyhow::bail!("git clone failed with exit code: {:?}", status.code());
        }
    }

    for domain in ["retail", "airline"] {
        let src = repo.join("data/tau2/domains").join(domain);
        let dst = cache.join(domain);
        std::fs::create_dir_all(&dst)?;
        for fname in ["tasks.json", "db.json", "split_tasks.json"] {
            std::fs::copy(src.join(fname), dst.join(fname))
                .map_err(|e| anyhow::anyhow!("copy {domain}/{fname}: {e}"))?;
        }
    }

    println!("tau2-bench data ready at {}", cache.display());
    println!(
        "Run: zeph bench run --dataset tau2-bench-retail --data-file {}/retail/tasks.json --output <dir>",
        cache.display()
    );
    Ok(())
}

fn handle_show(results: &std::path::Path) -> anyhow::Result<()> {
    if !results.exists() {
        anyhow::bail!("results file '{}' does not exist.", results.display());
    }
    let data = std::fs::read_to_string(results)?;
    println!("{data}");
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "handle_run This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
async fn handle_run(
    dataset: &str,
    output: &std::path::Path,
    data_file: Option<&std::path::Path>,
    scenario: Option<&str>,
    provider_name: Option<&str>,
    resume: bool,
    no_deterministic: bool,
    config_path: Option<&std::path::Path>,
    vault_override: Option<&str>,
    vault_key_override: Option<&std::path::Path>,
    vault_path_override: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let reg = DatasetRegistry::new();
    if reg.get(dataset).is_none() {
        anyhow::bail!(
            "unknown dataset '{dataset}'. Run `zeph bench list` to see available datasets."
        );
    }

    let data_path = resolve_data_path(dataset, data_file)?;

    let config = load_bench_config(
        config_path,
        vault_override,
        vault_key_override,
        vault_path_override,
    )
    .await?;

    let raw_provider = bench_provider(provider_name, &config)?;
    let provider = apply_deterministic_overrides(raw_provider, no_deterministic);

    let writer = ResultWriter::new(output)?;
    let completed_ids = if resume {
        writer
            .load_existing()?
            .map_or_default(|r| r.completed_ids())
    } else {
        std::collections::HashSet::new()
    };

    let opts = RunOptions {
        scenario_filter: scenario.map(ToOwned::to_owned),
        completed_ids,
        memory_mode: MemoryMode::Off,
    };

    let runner = BenchRunner::new(provider);
    let mut run = dispatch_run(&runner, dataset, &data_path, opts).await?;

    run.status = RunStatus::Completed;
    run.finished_at = finished_at_now();
    run.recompute_aggregate();
    writer.write(&run)?;

    println!(
        "Benchmark complete: {}/{} exact, mean score {:.4}",
        run.aggregate.exact_match, run.aggregate.total, run.aggregate.mean_score
    );
    println!("Results written to {}", writer.results_path().display());
    println!("Summary written to {}", writer.summary_path().display());
    Ok(())
}

/// Resolve the dataset file path from `--data-file` or exit with a clear error.
fn resolve_data_path(
    dataset: &str,
    data_file: Option<&std::path::Path>,
) -> anyhow::Result<std::path::PathBuf> {
    if let Some(p) = data_file {
        if !p.exists() {
            anyhow::bail!("data file '{}' does not exist.", p.display());
        }
        return Ok(p.to_path_buf());
    }
    anyhow::bail!(
        "--data-file <path> is required until automatic download is implemented. \
         Obtain the dataset file from the URL shown by `zeph bench list --dataset {dataset}`."
    );
}

/// Dispatch to the correct loader/evaluator pair based on dataset name.
async fn dispatch_run(
    runner: &BenchRunner,
    dataset: &str,
    data_path: &std::path::Path,
    opts: RunOptions,
) -> anyhow::Result<zeph_bench::BenchRun> {
    match dataset {
        "locomo" => Ok(runner
            .run_dataset(&LocomoLoader, &LocomoEvaluator, data_path, opts)
            .await?),
        "gaia" => Ok(runner
            .run_dataset(&GaiaLoader::all_levels(), &GaiaEvaluator, data_path, opts)
            .await?),
        "frames" => Ok(runner
            .run_dataset(&FramesLoader, &FramesEvaluator, data_path, opts)
            .await?),
        "longmemeval" => Ok(runner
            .run_dataset(&LongMemEvalLoader, &LongMemEvalEvaluator, data_path, opts)
            .await?),
        "tau2-bench-retail" => {
            let db = db_json_path(data_path)?;
            let env_factory = |_s: &zeph_bench::Scenario| RetailEnv::new_from_seed(&db);
            Ok(runner
                .run_dataset_with_env_factory(
                    &Tau2BenchLoader::retail(),
                    env_factory,
                    data_path,
                    opts,
                )
                .await?)
        }
        "tau2-bench-airline" => {
            let db = db_json_path(data_path)?;
            let env_factory = |_s: &zeph_bench::Scenario| AirlineEnv::new_from_seed(&db);
            Ok(runner
                .run_dataset_with_env_factory(
                    &Tau2BenchLoader::airline(),
                    env_factory,
                    data_path,
                    opts,
                )
                .await?)
        }
        other => anyhow::bail!(
            "no built-in runner for dataset '{other}'. \
             Supported: locomo, gaia, frames, longmemeval, tau2-bench-retail, tau2-bench-airline."
        ),
    }
}

/// Build a simple RFC 3339 timestamp for the `finished_at` field.
fn finished_at_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, mo, d, h, mi, s) = secs_to_ymdhms(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn secs_to_ymdhms(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    const SECS_PER_MIN: u64 = 60;
    const DAYS_PER_400Y: u64 = 146_097;

    let s = secs % SECS_PER_MIN;
    let total_mins = secs / SECS_PER_MIN;
    let mi = total_mins % 60;
    let total_hours = total_mins / 60;
    let h = total_hours % 24;
    let mut days = total_hours / 24;

    days += 719_468;
    let era = days / DAYS_PER_400Y;
    let doe = days % DAYS_PER_400Y;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    (y, mo, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression tests for #6037: `handle_bench_command`'s two `--baseline` /
    // non-baseline call sites hardcoded `None, None, None` instead of
    // forwarding the `--vault` CLI flag into `parse_vault_args`. Both
    // functions validate the vault backend before touching the network, so
    // this fails fast on the bogus override without requiring a live provider.

    #[tokio::test]
    async fn handle_run_baseline_rejects_invalid_vault_cli_override() {
        let dir = tempfile::tempdir().unwrap();
        let data_file = dir.path().join("data.jsonl");
        std::fs::write(&data_file, "").unwrap();
        let config_path = dir.path().join("missing-config.toml");
        let output = dir.path().join("out.json");

        let err = Box::pin(handle_run_baseline(
            "longmemeval",
            &output,
            Some(&data_file),
            None,
            None,
            false,
            false,
            Some(config_path.as_path()),
            Some("bogus_backend_name"),
            None,
            None,
        ))
        .await
        .expect_err("bogus --vault backend must be rejected");

        assert!(
            err.to_string().contains("unknown vault backend"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn handle_run_rejects_invalid_vault_cli_override() {
        let dir = tempfile::tempdir().unwrap();
        let data_file = dir.path().join("data.jsonl");
        std::fs::write(&data_file, "").unwrap();
        let config_path = dir.path().join("missing-config.toml");
        let output = dir.path().join("out.json");

        let err = handle_run(
            "longmemeval",
            &output,
            Some(&data_file),
            None,
            None,
            false,
            false,
            Some(config_path.as_path()),
            Some("bogus_backend_name"),
            None,
            None,
        )
        .await
        .expect_err("bogus --vault backend must be rejected");

        assert!(
            err.to_string().contains("unknown vault backend"),
            "unexpected error: {err}"
        );
    }

    // Regression tests for #6709: these sites used to call `std::process::exit(1)` directly,
    // bypassing `TracingGuards::drop`'s flush logic. They now report failure via
    // `anyhow::bail!`/`?`, which is unit-testable for the first time (the old behavior killed
    // the test process).

    #[test]
    fn handle_download_rejects_unknown_dataset() {
        let err = handle_download("not-a-real-dataset").expect_err("unknown dataset must error");
        assert!(
            err.to_string().contains("unknown dataset"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handle_download_reports_not_yet_implemented_for_known_dataset() {
        // "gaia" is a real, registered dataset with no download support yet.
        let err = handle_download("gaia").expect_err("unimplemented download must error");
        assert!(
            err.to_string().contains("not yet implemented"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handle_show_rejects_missing_results_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.json");
        let err = handle_show(&missing).expect_err("missing results file must error");
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_data_path_rejects_nonexistent_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.jsonl");
        let err = resolve_data_path("longmemeval", Some(&missing))
            .expect_err("nonexistent data file must error");
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_data_path_rejects_missing_data_file_flag() {
        let err =
            resolve_data_path("longmemeval", None).expect_err("missing --data-file must error");
        assert!(
            err.to_string().contains("--data-file"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn dispatch_run_rejects_unsupported_dataset() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let provider = AnyProvider::Mock(MockProvider::with_responses(vec![]));
        let runner = BenchRunner::new(provider);
        let opts = RunOptions {
            scenario_filter: None,
            completed_ids: std::collections::HashSet::new(),
            memory_mode: MemoryMode::Off,
        };
        let err = dispatch_run(
            &runner,
            "not-a-supported-dataset",
            std::path::Path::new("x"),
            opts,
        )
        .await
        .expect_err("unsupported dataset must error");
        assert!(
            err.to_string().contains("no built-in runner"),
            "unexpected error: {err}"
        );
    }
}
