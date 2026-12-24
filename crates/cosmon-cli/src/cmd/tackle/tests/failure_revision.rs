// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic races at the conditional failure-write boundary.

use std::cell::Cell;

use cosmon_core::collapse_contract::MoleculeRevision;
use cosmon_core::error::CosmonError;
use cosmon_state::{Fleet, MoleculeFilter};

use super::*;

struct RacingStore {
    inner: FileStore,
    conflicts: usize,
    saves: Cell<usize>,
}

impl StateStore for RacingStore {
    fn load_fleet(&self) -> Result<Fleet, CosmonError> {
        self.inner.load_fleet()
    }

    fn save_fleet(&self, fleet: &Fleet) -> Result<(), CosmonError> {
        self.inner.save_fleet(fleet)
    }

    fn load_molecule(&self, id: &MoleculeId) -> Result<MoleculeData, CosmonError> {
        self.inner.load_molecule(id)
    }

    fn load_molecule_revisioned(
        &self,
        id: &MoleculeId,
    ) -> Result<(MoleculeData, MoleculeRevision), CosmonError> {
        self.inner.load_molecule_revisioned(id)
    }

    fn save_molecule(&self, _id: &MoleculeId, _data: &MoleculeData) -> Result<(), CosmonError> {
        Err(CosmonError::StateStore {
            reason: "failure handling must never save unconditionally".to_owned(),
        })
    }

    fn save_molecule_if_revision(
        &self,
        id: &MoleculeId,
        data: &MoleculeData,
        revision: &MoleculeRevision,
    ) -> Result<(), CosmonError> {
        let attempt = self.saves.get() + 1;
        self.saves.set(attempt);
        if attempt <= self.conflicts {
            let mut concurrent = self.inner.load_molecule(id)?;
            concurrent
                .variables
                .insert("concurrent".to_owned(), attempt.to_string());
            self.inner.save_molecule(id, &concurrent)?;
        }
        self.inner.save_molecule_if_revision(id, data, revision)
    }

    fn list_molecules(&self, filter: &MoleculeFilter) -> Result<Vec<MoleculeData>, CosmonError> {
        self.inner.list_molecules(filter)
    }
}

#[test]
fn failure_collapse_reloads_once_and_retains_the_racing_write() -> anyhow::Result<()> {
    let (_tmp, state_dir) = make_store();
    let store = RacingStore {
        inner: FileStore::new(&state_dir),
        conflicts: 1,
        saves: Cell::new(0),
    };
    let mol = sample_molecule("task-20261212-abcd", MoleculeStatus::Running);
    store.inner.save_molecule(&mol.id, &mol)?;
    assert_eq!(
        collapse_failed_step(&store, &mol.id, &mol, "executor failed")?,
        MoleculeStatus::Collapsed
    );
    let saved = store.inner.load_molecule(&mol.id)?;
    assert_eq!(
        saved.variables.get("concurrent").map(String::as_str),
        Some("1")
    );
    assert_eq!(saved.collapse_reason.as_deref(), Some("executor failed"));
    assert_eq!(store.saves.get(), 2);
    Ok(())
}

#[test]
fn failure_collapse_reports_a_second_conflict_without_blind_save() -> anyhow::Result<()> {
    let (_tmp, state_dir) = make_store();
    let store = RacingStore {
        inner: FileStore::new(&state_dir),
        conflicts: 2,
        saves: Cell::new(0),
    };
    let mol = sample_molecule("task-20261212-abcd", MoleculeStatus::Running);
    store.inner.save_molecule(&mol.id, &mol)?;
    let error = collapse_failed_step(&store, &mol.id, &mol, "executor failed").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CosmonError>(),
        Some(CosmonError::RevisionConflict(_))
    ));
    let saved = store.inner.load_molecule(&mol.id)?;
    assert_eq!(saved.status, MoleculeStatus::Running);
    assert_eq!(
        saved.variables.get("concurrent").map(String::as_str),
        Some("2")
    );
    assert_eq!(store.saves.get(), 2);
    Ok(())
}

#[test]
fn failure_collapse_preserves_another_actors_transition() -> anyhow::Result<()> {
    for status in [
        MoleculeStatus::Completed,
        MoleculeStatus::Collapsed,
        MoleculeStatus::Frozen,
        MoleculeStatus::Starved,
    ] {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("task-20261212-abcd", MoleculeStatus::Running);
        let mut concurrent = mol.clone();
        concurrent.status = status;
        concurrent.collapse_reason = Some("other actor".to_owned());
        store.save_molecule(&mol.id, &concurrent)?;
        let (_, before) = store.load_molecule_revisioned(&mol.id)?;
        assert_eq!(
            collapse_failed_step(&store, &mol.id, &mol, "executor failed")?,
            status
        );
        let (_, after) = store.load_molecule_revisioned(&mol.id)?;
        assert_eq!(after, before);
    }
    Ok(())
}
