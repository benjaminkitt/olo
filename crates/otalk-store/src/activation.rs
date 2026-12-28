//! Only the broker samples these counters. A check receives no live record values.

use anyhow::{Result, ensure};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::fmt::Write;

use crate::Store;

impl Store {
    /// Return schema and shared-record versions, then a digest of decisions
    /// that still apply to the bound app. Private drafts move at the window's
    /// safe point and must not invalidate an unrelated grouping change.
    pub fn activation_inputs(&self, id: &str, now: i64) -> Result<(i64, i64, String)> {
        ensure!(self.is_live(), "Only the profile owner knows the live revision.");
        let (schema, records, active) = self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let schema = tx.query_row("select coalesce(max(id),0) from changes", [], |r| r.get::<_, i64>(0))?;
            let records = crate::data::shared_revision_in(&tx)?;
            let active = tx.query_row("select id,version from apps where origin=? and removed is null", [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).optional()?;
            tx.commit()?;
            Ok((schema, records, active))
        })?;
        let mut hash = Sha256::new();
        if let Some((app, revision)) = active {
            let conn = self.0.gate.decisions.lock().unwrap();
            let mut query = conn.prepare_cached(
                "select scope,key,source,fields,allowed,once_only,issued,expires
                from grants where app=?1 and revision=?2 and (expires is null or (issued<=?3 and expires>?3))
                order by scope,key",
            )?;
            let mut rows = query.query(rusqlite::params![app, revision, now])?;
            while let Some(r) = rows.next()? {
                for i in 0..4 {
                    let value = r.get_ref(i)?.as_str()?;
                    hash.update((value.len() as u64).to_be_bytes());
                    hash.update(value.as_bytes());
                }
                for i in 4..8 {
                    hash.update(r.get::<_, Option<i64>>(i)?.unwrap_or(i64::MIN).to_be_bytes());
                }
            }
        }
        let mut out = String::with_capacity(64);
        for byte in hash.finalize() {
            write!(out, "{byte:02x}")?;
        }
        Ok((schema, records, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Edit, Long, Parts, Who};
    use serde_json::json;

    #[test]
    fn grant_expiry_and_new_rows_invalidate_a_preparation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(tmp.path())?;
        let initial = store.activation_inputs("ledger", 0)?;
        let ready = store.bind(
            "ledger",
            Parts {
                title: "Ledger".into(),
                code: r#"app Ledger {
                needs RecordLine read because "Read ledger rows."
                view { Text("{RecordLine.all().count}") }
            }
            kind RecordLine { name: Text }
            "#
                .into(),
                ..Default::default()
            },
            1,
        )?;
        let access = &ready.program.needs[0].access;
        let empty = store.activation_inputs("ledger", 1)?;
        assert_ne!(initial.0, empty.0);
        store.grant(&ready, access, Long::Quarter, 5)?;
        let granted = store.activation_inputs("ledger", 5)?;
        assert_ne!(empty.2, granted.2);
        assert_eq!(empty.2, store.activation_inputs("ledger", 900005)?.2);
        store.edit(&[Edit::Add { kind: "RecordLine".into(), id: "one".into(), body: json!({"name":"A"}) }], &Who::default())?;
        let added = store.activation_inputs("ledger", 6)?;
        assert_ne!(granted.1, added.1);
        assert_eq!(granted.2, added.2);
        Ok(())
    }
}
