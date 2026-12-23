//! Stage-checkpoint guard for `celo-reth snapshot-manifest`.
//!
//! `celo-reth snapshot-manifest` runs reth's own
//! [`SnapshotManifestCommand`](reth_cli_commands::download::manifest_cmd::SnapshotManifestCommand),
//! which packages the source datadir's MDBX verbatim, stage checkpoints included.
//! [`ensure_migrated_stages_complete`] runs first and refuses to publish a Celo Mainnet datadir
//! whose checkpoints would make the snapshot unbootable.
//!
//! # Why
//!
//! Celo Mainnet is a migrated chain: blocks `1..CEL2_MIGRATION_BLOCK_NUMBER` are header-only dummy
//! placeholders with no bodies. A node restored from a snapshot runs the pipeline for every stage
//! whose checkpoint is behind the snapshot block. For the stages in `MIGRATED_CHAIN_STAGES` that
//! run starts in the header-only range and dies with `ProviderError::BlockBodyIndicesNotFound(1)`
//! ("block meta not found for block #1").
//!
//! Live sync writes every stage checkpoint each time it persists blocks, so a node datadir has all
//! of them at the tip. A lagging checkpoint only arises from stage operations outside live sync
//! (a stage drop or unwind, or a snapshot download that reset the index stages). The guard reads
//! the checkpoints read-only and never writes the database.

use eyre::{Result, WrapErr};
use reth_db::{Database, mdbx::DatabaseArguments, open_db_read_only, tables};
use reth_db_api::transaction::DbTx;
use reth_stages_types::StageId;
use std::path::Path;
use tracing::info;

use crate::chainspec::CEL2_MIGRATION_BLOCK_NUMBER;
use celo_revm::constants::CELO_MAINNET_CHAIN_ID;

/// Pipeline stages that consume transaction bodies (or trie state derived from them) and therefore
/// cannot be rebuilt over Celo's header-only pre-migration placeholder blocks. If any is shipped
/// behind the snapshot block, a from-snapshot pipeline run rebuilds it from block 1 and fails with
/// `BlockBodyIndicesNotFound(1)`.
const MIGRATED_CHAIN_STAGES: [StageId; 6] = [
    StageId::SenderRecovery,
    StageId::TransactionLookup,
    StageId::IndexAccountHistory,
    StageId::IndexStorageHistory,
    StageId::MerkleExecute,
    StageId::MerkleUnwind,
];

/// Checks that every `MIGRATED_CHAIN_STAGES` checkpoint in a Celo Mainnet source datadir has
/// reached the snapshot block, and errors with the lagging stages otherwise.
///
/// The snapshot block is `block_arg` (`--block`) if given, else the source's `Finish` checkpoint. A
/// `block_arg` above the `Finish` checkpoint is rejected, and so is any snapshot block below
/// [`CEL2_MIGRATION_BLOCK_NUMBER`].
/// The source MDBX is opened read-only. Other chains have no header-only range, so for any other
/// `chain_id` this returns `Ok` without touching the filesystem.
pub fn ensure_migrated_stages_complete(
    source_datadir: &Path,
    chain_id: u64,
    block_arg: Option<u64>,
) -> Result<()> {
    if chain_id != CELO_MAINNET_CHAIN_ID {
        return Ok(());
    }

    // Same candidate order as the upstream command uses to find the source database.
    let db_dir = source_datadir.join("db");
    let db_dir = if db_dir.exists() { db_dir } else { source_datadir.to_path_buf() };
    let db = open_db_read_only(&db_dir, DatabaseArguments::default()).wrap_err_with(|| {
        format!(
            "failed to open the source database at {} read-only to check its stage checkpoints",
            db_dir.display()
        )
    })?;
    let tx = db.tx()?;
    let checkpoint_block = |stage: StageId| -> Result<Option<u64>> {
        Ok(tx
            .get::<tables::StageCheckpoints>(stage.to_string())?
            .map(|checkpoint| checkpoint.block_number))
    };

    let snapshot_block = match (block_arg, checkpoint_block(StageId::Finish)?) {
        (Some(block), Some(finish)) if block > finish => eyre::bail!(
            "--block {block} is above the source's Finish stage checkpoint {finish}; refusing to \
             publish a snapshot beyond the data the source datadir contains"
        ),
        (Some(block), _) => block,
        (None, Some(finish)) => finish,
        (None, None) => eyre::bail!(
            "the source database at {} has no Finish stage checkpoint, so the snapshot block is \
             unknown; pass --block",
            db_dir.display()
        ),
    };

    // `reth stage drop` resets `Finish` to 0 together with the dropped stage, so comparing the
    // stages with the snapshot block alone would accept that datadir.
    if snapshot_block < CEL2_MIGRATION_BLOCK_NUMBER {
        eyre::bail!(
            "refusing to publish a snapshot at block {snapshot_block}, below the migration block \
             {CEL2_MIGRATION_BLOCK_NUMBER}. A Finish stage checkpoint this low means a stage was \
             dropped or unwound and the source node has not persisted blocks through live sync \
             since."
        );
    }

    let mut lagging = Vec::new();
    for stage in MIGRATED_CHAIN_STAGES {
        let block = checkpoint_block(stage)?.unwrap_or(0);
        if block < snapshot_block {
            lagging.push(format!("{stage} at block {block}"));
        }
    }
    if !lagging.is_empty() {
        eyre::bail!(
            "refusing to publish a snapshot at block {snapshot_block}: stage checkpoints behind \
             the snapshot block: {}. A node restored from this snapshot re-runs each lagging stage \
             from its checkpoint, and a checkpoint inside the header-only pre-migration blocks \
             makes that run fail with BlockBodyIndicesNotFound(1). The source must be a node \
             datadir that has persisted blocks through live sync since any manual stage operation.",
            lagging.join(", ")
        );
    }

    info!(
        target: "reth::cli",
        snapshot_block,
        "Migrated-chain stage checkpoints have reached the snapshot block"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_db::init_db;
    use reth_db_api::transaction::DbTxMut;
    use reth_stages_types::StageCheckpoint;

    const FINISH_BLOCK: u64 = CEL2_MIGRATION_BLOCK_NUMBER + 100;

    /// Writes exactly the given stage checkpoints to a new database at `db_dir`.
    fn write_checkpoints(db_dir: &Path, checkpoints: &[(StageId, u64)]) {
        let db = init_db(db_dir, DatabaseArguments::default()).unwrap();
        let tx = db.tx_mut().unwrap();
        for (stage, block) in checkpoints {
            tx.put::<tables::StageCheckpoints>(stage.to_string(), StageCheckpoint::new(*block))
                .unwrap();
        }
        tx.commit().unwrap();
    }

    /// Creates a datadir whose `db/` holds exactly the given stage checkpoints.
    fn datadir_with_checkpoints(checkpoints: &[(StageId, u64)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_checkpoints(&dir.path().join("db"), checkpoints);
        dir
    }

    /// `Finish` and every migrated-chain stage at [`FINISH_BLOCK`].
    fn complete_checkpoints() -> Vec<(StageId, u64)> {
        let mut checkpoints: Vec<_> =
            MIGRATED_CHAIN_STAGES.iter().map(|stage| (*stage, FINISH_BLOCK)).collect();
        checkpoints.push((StageId::Finish, FINISH_BLOCK));
        checkpoints
    }

    fn check(dir: &tempfile::TempDir, block_arg: Option<u64>) -> Result<()> {
        ensure_migrated_stages_complete(dir.path(), CELO_MAINNET_CHAIN_ID, block_arg)
    }

    #[test]
    fn passes_when_every_stage_has_reached_the_snapshot_block() {
        let dir = datadir_with_checkpoints(&complete_checkpoints());
        check(&dir, None).unwrap();
        check(&dir, Some(FINISH_BLOCK)).unwrap();
        check(&dir, Some(FINISH_BLOCK - 1)).unwrap();

        // An explicit `--block` stands in for a missing `Finish` checkpoint.
        let without_finish: Vec<_> = complete_checkpoints()
            .into_iter()
            .filter(|(stage, _)| *stage != StageId::Finish)
            .collect();
        check(&datadir_with_checkpoints(&without_finish), Some(FINISH_BLOCK)).unwrap();

        // The source path may be the database directory itself.
        let db_dir = tempfile::tempdir().unwrap();
        write_checkpoints(db_dir.path(), &complete_checkpoints());
        check(&db_dir, None).unwrap();
    }

    #[test]
    fn rejects_lagging_stages_and_names_them() {
        // A stage with a checkpoint behind the snapshot block.
        let mut checkpoints = complete_checkpoints();
        for (stage, block) in &mut checkpoints {
            if *stage == StageId::TransactionLookup {
                *block = 0;
            }
        }
        let err = check(&datadir_with_checkpoints(&checkpoints), None).unwrap_err().to_string();
        assert!(err.contains("TransactionLookup at block 0"), "unexpected error: {err}");
        assert!(
            err.contains(&format!("snapshot at block {FINISH_BLOCK}")),
            "unexpected error: {err}"
        );
        assert!(err.contains("BlockBodyIndicesNotFound(1)"), "unexpected error: {err}");
        assert!(!err.contains("SenderRecovery"), "unexpected error: {err}");

        // A stage with no checkpoint row at all counts as block 0.
        let without_merkle: Vec<_> = complete_checkpoints()
            .into_iter()
            .filter(|(stage, _)| *stage != StageId::MerkleExecute)
            .collect();
        let err = check(&datadir_with_checkpoints(&without_merkle), None).unwrap_err().to_string();
        assert!(err.contains("MerkleExecute at block 0"), "unexpected error: {err}");
        assert!(!err.contains("TransactionLookup"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_a_snapshot_block_below_the_migration_block() {
        // The shape `stage drop tx-lookup` leaves: it resets the dropped stage and `Finish`.
        let mut dropped = complete_checkpoints();
        for (stage, block) in &mut dropped {
            if matches!(*stage, StageId::TransactionLookup | StageId::Finish) {
                *block = 0;
            }
        }
        let err = check(&datadir_with_checkpoints(&dropped), None).unwrap_err().to_string();
        assert!(err.contains("snapshot at block 0"), "unexpected error: {err}");
        assert!(err.contains("below the migration block"), "unexpected error: {err}");

        // The migration block is the first valid snapshot block, also for an explicit `--block`.
        let dir = datadir_with_checkpoints(&complete_checkpoints());
        check(&dir, Some(CEL2_MIGRATION_BLOCK_NUMBER)).unwrap();
        let err = check(&dir, Some(CEL2_MIGRATION_BLOCK_NUMBER - 1)).unwrap_err().to_string();
        assert!(err.contains("below the migration block"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_a_source_it_cannot_verify() {
        // No `Finish` checkpoint and no `--block`: the snapshot block is unknown.
        let without_finish: Vec<_> = complete_checkpoints()
            .into_iter()
            .filter(|(stage, _)| *stage != StageId::Finish)
            .collect();
        let err = check(&datadir_with_checkpoints(&without_finish), None).unwrap_err().to_string();
        assert!(err.contains("no Finish stage checkpoint"), "unexpected error: {err}");

        // An explicit `--block` above the `Finish` checkpoint.
        let dir = datadir_with_checkpoints(&complete_checkpoints());
        let err = check(&dir, Some(FINISH_BLOCK + 1)).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "--block {} is above the source's Finish stage checkpoint {FINISH_BLOCK}",
                FINISH_BLOCK + 1
            )),
            "unexpected error: {err}"
        );

        // A datadir without a database.
        let empty = tempfile::tempdir().unwrap();
        let err = check(&empty, Some(FINISH_BLOCK)).unwrap_err().to_string();
        assert!(err.contains("failed to open the source database"), "unexpected error: {err}");
    }

    #[test]
    fn skips_chains_without_a_migration() {
        let missing = Path::new("/nonexistent/celo-reth-snapshot-source");
        ensure_migrated_stages_complete(missing, 11_142_220, None).unwrap();
        assert!(ensure_migrated_stages_complete(missing, CELO_MAINNET_CHAIN_ID, None).is_err());
    }
}
