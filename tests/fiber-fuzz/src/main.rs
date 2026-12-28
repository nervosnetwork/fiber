use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use fiber_fuzz::prng::parse_seed_or_sha;
use fiber_fuzz::{
    channel_v2, gossip_policy, graph_router, run_canary_fuzz, run_smoke_suite, store_index,
    watchtower_reconcile,
};

const USAGE: &str = "\
usage:
  fiber-fuzz smoke [seed|sha]
  fiber-fuzz <target> [seed|sha] [--steps N] [--max-seconds N]
targets:
  channel_v2 | graph_router | watchtower_reconcile | store_index | gossip_policy | canary";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        bail!("{USAGE}");
    };
    if cmd == "--help" || cmd == "-h" {
        println!("{USAGE}");
        return Ok(());
    }

    let mut seed: Option<u64> = None;
    let mut steps: Option<usize> = None;
    let mut max_seconds: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--steps" => {
                let parsed: usize = args
                    .next()
                    .context("provide a value for --steps")?
                    .parse()
                    .context("invalid --steps")?;
                ensure!(parsed > 0, "--steps must be >= 1");
                steps = Some(parsed);
            }
            "--max-seconds" => {
                let parsed: u64 = args
                    .next()
                    .context("provide a value for --max-seconds")?
                    .parse()
                    .context("invalid --max-seconds")?;
                ensure!(parsed > 0, "--max-seconds must be >= 1");
                max_seconds = Some(parsed);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if !arg.starts_with('-') && seed.is_none() => {
                seed = Some(parse_seed_or_sha(&arg)?);
            }
            _ => bail!("unexpected argument {arg}\n{USAGE}"),
        }
    }
    let base_seed = seed.unwrap_or(42);

    if cmd == "smoke" {
        ensure!(
            steps.is_none() && max_seconds.is_none(),
            "`smoke` does not accept --steps or --max-seconds\n{USAGE}"
        );
        let t0 = Instant::now();
        let outcomes = run_smoke_suite(base_seed)?;
        let total_ms = t0.elapsed().as_millis();
        for o in &outcomes {
            let ops_per_sec = if o.wall_ms > 0 {
                (o.steps as u128 * 1000) / (o.wall_ms as u128)
            } else {
                o.steps as u128 * 1000
            };
            println!(
                "PASS fiber-fuzz {} seed={} steps={} wall_ms={} ops/s={} digest={}",
                o.target,
                o.seed,
                o.steps,
                o.wall_ms,
                ops_per_sec,
                &o.digest[..16]
            );
        }
        println!("SMOKE PASS total_ms={total_ms} targets={}", outcomes.len());
        return Ok(());
    }

    let runner: fn(u64, usize) -> Result<String> = match cmd.as_str() {
        "channel_v2" => channel_v2::run_channel_v2_fuzz,
        "graph_router" => graph_router::run_graph_router_fuzz,
        "watchtower_reconcile" => watchtower_reconcile::run_watchtower_reconcile_fuzz,
        "store_index" => store_index::run_store_index_fuzz,
        "gossip_policy" => gossip_policy::run_gossip_policy_fuzz,
        "canary" => run_canary_fuzz,
        other => bail!("unknown target '{other}'\n{USAGE}"),
    };

    let default_steps = match cmd.as_str() {
        "channel_v2" => 100_000,
        "gossip_policy" => 100_000,
        "graph_router" => 100_000,
        "watchtower_reconcile" => 100_000,
        "store_index" => 100_000,
        "canary" => 1_000,
        _ => 10_000,
    };

    if let Some(secs) = max_seconds {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut iter = 0u64;
        let mut total_steps = 0usize;
        let chunk = steps.unwrap_or(10_000);
        // Always execute at least 1 full iteration so `--max-seconds` never exits 0 on 0 work.
        loop {
            let cur_seed = base_seed.wrapping_add(iter);
            let digest = runner(cur_seed, chunk)?;
            total_steps += chunk;
            iter += 1;
            println!(
                "PASS fiber-fuzz {cmd} seed={cur_seed} steps={chunk} digest={}",
                &digest[..16]
            );
            if Instant::now() >= deadline {
                break;
            }
        }
        println!(
            "DONE fiber-fuzz {cmd} seeds={iter} total_steps={total_steps} budget={}s",
            secs
        );
    } else {
        let step_budget = steps.unwrap_or(default_steps);
        let t0 = Instant::now();
        let digest = runner(base_seed, step_budget)?;
        let wall_ms = t0.elapsed().as_millis();
        let ops_per_sec = (step_budget as u128 * 1000)
            .checked_div(wall_ms)
            .unwrap_or(step_budget as u128 * 1000);
        println!(
            "PASS fiber-fuzz {cmd} seed={base_seed} steps={step_budget} wall_ms={wall_ms} ops/s={ops_per_sec} digest={digest}"
        );
    }
    Ok(())
}
