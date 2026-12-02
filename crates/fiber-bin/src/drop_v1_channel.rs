//! `fnn drop-v1-channel`: offline pre-migration archive of selected V1 channels.
//!
//! Selected channels are archived. If the actor is missing, matching local V1
//! watchtower rows are deleted without archiving. This does not close funding or
//! recover funds. Run it while the node is stopped, then start the node so the
//! normal migration can proceed.

use std::path::PathBuf;

use fnn::fiber_types::Hash256;
use fnn::store::{drop_v1_channels, V1ChannelArchiveSummary};

fn usage() -> &'static str {
    "Usage: fnn drop-v1-channel --store-path <path> --channel-id <hex> [--channel-id <hex> ...] [--dry-run] [--yes]\n\
     \n\
     --store-path   Fiber store directory (the node's <base>/fiber/store).\n\
     --channel-id   Archive this V1 channel, or delete its orphan local watchtower rows. Repeatable.\n\
     --dry-run      Show what would be archived or permanently deleted without writing.\n\
     --yes          Apply without a prompt or orphan evidence checks. Run --dry-run first.\n\
                    --dry-run takes precedence over --yes and never writes.\n\
     \n\
     WARNING: this does not close the funding transaction. If the funding output is\n\
     already on chain, the funds can remain locked or be lost. Back up the store first."
}

fn parse_hex_id(value: &str) -> Result<Hash256, String> {
    value
        .parse::<Hash256>()
        .map_err(|error| format!("invalid channel id {value:?}: {error}"))
}

fn print_summaries(summaries: &[V1ChannelArchiveSummary]) {
    for summary in summaries {
        eprintln!("channel: {}", summary.channel_id);
        eprintln!("  state: {}", summary.state);
        if let Some(hash) = &summary.funding_tx_hash {
            eprintln!("  funding_tx: {hash}");
        }
        if let Some(outpoint) = &summary.funding_outpoint {
            eprintln!("  funding_outpoint: {outpoint}");
        }
        if summary.deleted_watchtower_keys.is_empty() {
            eprintln!(
                "  active keys to archive: {} (watchtower: {})",
                summary.archived_keys, summary.watchtower_keys
            );
        } else {
            eprintln!("  WARNING: permanent deletion disables local watchtower protection. Verify settlement on chain and back up the store first.");
            for key in &summary.deleted_watchtower_keys {
                eprintln!("  local watchtower key to delete without archiving: {key}");
            }
        }
    }
}

fn confirm() -> Result<(), String> {
    eprintln!(
        "\nApply the archive or permanent deletion shown above?\n\
         It does not close the funding transaction. If funding is already on chain,\n\
         the funds may be permanently lost.\n\
         Type 'yes' to continue:"
    );
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|error| format!("failed to read confirmation: {error}"))?;
    if input.trim().eq_ignore_ascii_case("yes") {
        Ok(())
    } else {
        Err("aborted".to_owned())
    }
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut store_path: Option<PathBuf> = None;
    let mut channel_ids = Vec::new();
    let mut dry_run = false;
    let mut yes = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--store-path" => {
                let value = args.next().ok_or("--store-path requires a value")?;
                store_path = Some(PathBuf::from(value));
            }
            "--channel-id" => {
                let value = args.next().ok_or("--channel-id requires a value")?;
                channel_ids.push(parse_hex_id(&value)?);
            }
            "--dry-run" => dry_run = true,
            "--yes" | "-y" => yes = true,
            "--help" | "-h" => {
                eprintln!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
    }

    let store_path = store_path.ok_or_else(|| format!("--store-path is required\n{}", usage()))?;
    if channel_ids.is_empty() {
        return Err(format!(
            "at least one --channel-id is required\n{}",
            usage()
        ));
    }

    if dry_run || !yes {
        let summaries = drop_v1_channels(&store_path, &channel_ids, false)?;
        print_summaries(&summaries);
        if dry_run {
            eprintln!("\nDry run: no records were changed.");
            return Ok(());
        }
        confirm()?;
    } else {
        eprintln!("WARNING: --yes skips orphan evidence checks. Deleting local V1 watchtower rows permanently disables their protection, even if funding outpoints conflict. Back up the store and verify settlement on chain first.");
    }

    let applied = drop_v1_channels(&store_path, &channel_ids, true)?;
    for summary in &applied {
        for key in &summary.deleted_watchtower_keys {
            eprintln!(
                "channel {}: deleted local watchtower key {key} without archiving",
                summary.channel_id
            );
        }
    }
    eprintln!(
        "\nRemoved selected active V1 records for {} channel(s). The database version was not changed; start the node to run the normal migration.",
        applied.len()
    );
    Ok(())
}
