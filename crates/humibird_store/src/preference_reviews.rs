//! Pending preference reviews and their prepared edits survive a restart.

use anyhow::Result;
use futures::executor::block_on;

use crate::Store;

pub struct PreferenceReview {
    pub id: i64,
    pub session_id: String,
    pub seq: i64,
    pub user_message: String,
    pub provider: Option<String>,
    pub update_json: Option<String>,
}

impl Store {
    pub fn next_preference_review(&self) -> Result<Option<PreferenceReview>> {
        let row = self
            .connection
            .select_row::<(i64, String, i64, String, Option<String>, Option<String>)>(
                "SELECT r.id, m.session_id, m.seq,
                    CASE WHEN length(CAST(m.content AS BLOB)) <= 8192 THEN m.content ELSE '' END,
                    r.provider, r.update_json
             FROM preference_reviews r JOIN messages m ON m.id = r.message_id
             ORDER BY r.id LIMIT 1",
            )?()?;
        Ok(row.map(
            |(id, session_id, seq, user_message, provider, update_json)| PreferenceReview {
                id,
                session_id,
                seq,
                user_message,
                provider,
                update_json,
            },
        ))
    }

    /// Persists the prepared edit before the file write. The first edit staged
    /// for a job is the edit recovered after a restart.
    pub fn stage_preference_review(&self, id: i64, update_json: String) -> Result<Option<String>> {
        block_on(self.connection.write(move |connection| -> Result<_> {
            connection.with_savepoint("stage_preference_review", || {
                connection.exec_bound::<(i64, &str)>(
                    "UPDATE preference_reviews SET update_json = ?2
                     WHERE id = ?1 AND update_json IS NULL",
                )?((id, update_json.as_str()))?;
                connection.select_row_bound::<i64, String>(
                    "SELECT update_json FROM preference_reviews WHERE id = ?",
                )?(id)
            })
        }))
    }

    pub fn complete_preference_review(&self, id: i64) -> Result<()> {
        block_on(self.connection.write(move |connection| -> Result<()> {
            connection.exec_bound::<i64>("DELETE FROM preference_reviews WHERE id = ?")?(id)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Role, Schema};
    use sqlez::domain::Domain;
    use sqlez::thread_safe_connection::ThreadSafeConnection;

    #[test]
    fn reviewing_a_completed_turn_survives_migration_and_reopen() {
        struct BeforeReview;
        impl Domain for BeforeReview {
            const NAME: &str = Schema::NAME;
            const MIGRATIONS: &[&str] = Schema::MIGRATIONS.split_last().unwrap().1;
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.db");
        let legacy = block_on(
            ThreadSafeConnection::builder::<BeforeReview>(&path.to_string_lossy(), true).build(),
        )
        .unwrap();
        drop(legacy);

        let store = Store::open(&path).unwrap();
        let session = store
            .create_session("/work", Some("provider"), None)
            .unwrap();
        let message = store
            .append_message(&session.id, Role::User, "Always answer briefly.")
            .unwrap();
        assert!(store.next_preference_review().unwrap().is_none());
        store
            .append_reply_for_memory_review(&session.id, "Understood.", message.seq)
            .unwrap();
        let job = store.next_preference_review().unwrap().unwrap();
        assert_eq!(job.session_id, session.id);
        assert_eq!(job.seq, message.seq);
        assert_eq!(job.provider.as_deref(), Some("provider"));
        assert!(job.update_json.is_none());
        store
            .stage_preference_review(job.id, "prepared".into())
            .unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        let restored = store.next_preference_review().unwrap().unwrap();
        assert_eq!(restored.id, job.id);
        assert_eq!(restored.update_json.as_deref(), Some("prepared"));
        assert_eq!(
            store
                .stage_preference_review(job.id, "later".into())
                .unwrap()
                .as_deref(),
            Some("prepared")
        );
        store.complete_preference_review(job.id).unwrap();
        assert!(store.next_preference_review().unwrap().is_none());
    }

    #[test]
    fn deleting_the_source_removes_the_pending_review() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("sessions.db")).unwrap();
        let root = store.create_session("/work", None, None).unwrap();
        let child = store
            .create_subagent_session(&root.id, "call", "/work", None, None)
            .unwrap();
        let child_user = store
            .append_message(&child.id, Role::User, "delegated request")
            .unwrap();
        store
            .append_reply_for_memory_review(&child.id, "result", child_user.seq)
            .unwrap();
        assert!(store.next_preference_review().unwrap().is_none());

        let user = store
            .append_message(&root.id, Role::User, "Always answer briefly.")
            .unwrap();
        store
            .append_reply_for_memory_review(&root.id, "Understood.", user.seq)
            .unwrap();
        let id = store.next_preference_review().unwrap().unwrap().id;
        store.delete_thread(&root.id).unwrap();
        assert!(store.next_preference_review().unwrap().is_none());
        assert!(
            store
                .stage_preference_review(id, "stale".into())
                .unwrap()
                .is_none()
        );
    }
}
