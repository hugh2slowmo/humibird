use std::path::Path;
use std::time::Duration;

use futures::{FutureExt as _, future::Either};
use gpui::{BackgroundExecutor, Context};
use humibird_agent::{PreferenceConflict, PreferenceUpdate, preference_update};
use humibird_memory::{Memory, MemoryPaths};
use humibird_providers::Provider;
use humibird_store::{PreferenceReview, Store};

use crate::HumibirdRoot;

pub(crate) const IDLE_DELAY: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

impl HumibirdRoot {
    pub(crate) fn schedule_preference_review(&mut self, cx: &mut Context<Self>) {
        self.preference_review = None;
        if !self.config.automatic_memory.unwrap_or(true) {
            return;
        }
        let (Some(profile), Some(store), Ok(provider)) =
            (&self.profile, &self.store, &self.provider)
        else {
            return;
        };
        let path = MemoryPaths::in_profile(profile.root()).user;
        let store = store.clone();
        let provider = provider.clone();
        let provider_id = self.config.provider.id.clone();
        let model = self.model.clone();
        let executor = cx.background_executor().clone();

        self.preference_review = Some(cx.spawn(async move |this, cx| {
            let mut delay = IDLE_DELAY;
            loop {
                executor.timer(delay).await;
                delay = IDLE_DELAY;
                // Bound each burst so startup never launches a large backlog at once.
                for _ in 0..4 {
                    if !this
                        .update(cx, |root, _| !root.turn_running())
                        .unwrap_or(false)
                    {
                        return;
                    }
                    let read_store = store.clone();
                    let job = executor
                        .spawn(async move { read_store.next_preference_review() })
                        .await;
                    let job = match job {
                        Ok(Some(job)) => job,
                        Ok(None) => return,
                        Err(error) => {
                            log::warn!("could not load pending memory review: {error:#}");
                            delay = RETRY_DELAY;
                            break;
                        }
                    };

                    let outcome = prepare(
                        &executor,
                        provider.as_ref(),
                        &provider_id,
                        &model,
                        &path,
                        &job,
                    )
                    .await;
                    // Publish on the event loop with no await between verifying that
                    // the job still exists and applying its edit. Starting a turn
                    // cancels this task while an extraction request is in flight.
                    let result = this.update(cx, |root, _| -> Result<bool, String> {
                        if root.turn_running() {
                            return Ok(false);
                        }
                        let update = outcome?;
                        publish(&store, &path, &job, update)?;
                        Ok(true)
                    });
                    match result {
                        Ok(Ok(true)) => {}
                        Ok(Ok(false)) | Err(_) => return,
                        Ok(Err(error)) => {
                            log::warn!(
                                "memory review for {} #{} will retry: {error}",
                                job.session_id,
                                job.seq
                            );
                            delay = RETRY_DELAY;
                            break;
                        }
                    }
                }
            }
        }));
    }
}

async fn prepare(
    executor: &BackgroundExecutor,
    provider: &dyn Provider,
    provider_id: &str,
    model: &str,
    path: &Path,
    job: &PreferenceReview,
) -> Result<Option<String>, String> {
    if job.update_json.is_some() {
        return Ok(job.update_json.clone());
    }
    if job.provider.as_deref() != Some(provider_id) {
        return Ok(None);
    }
    let path = path.to_path_buf();
    let existing = executor
        .spawn(async move { Memory::load(&path) })
        .await
        .map_err(|error| error.to_string())?;
    let request = preference_update(provider, model, &existing, &job.user_message);
    let update =
        match futures::future::select(request.boxed_local(), executor.timer(REQUEST_TIMEOUT)).await
        {
            Either::Left((result, _)) => result.map_err(|error| error.to_string())?,
            Either::Right(_) => return Err("preference extraction timed out".to_owned()),
        };
    update
        .map(|update| serde_json::to_string(&update))
        .transpose()
        .map_err(|error| error.to_string())
}

fn publish(
    store: &Store,
    path: &Path,
    job: &PreferenceReview,
    update: Option<String>,
) -> Result<(), String> {
    if let Some(update) = update
        && let Some(staged) = store
            .stage_preference_review(job.id, update)
            .map_err(|error| error.to_string())?
    {
        let edit: PreferenceUpdate =
            serde_json::from_str(&staged).map_err(|error| error.to_string())?;
        match edit.apply(path) {
            Ok(true) => log::info!("updated user memory from {} #{}", job.session_id, job.seq),
            Ok(false) => {}
            Err(error) if error.is::<PreferenceConflict>() => {
                log::info!(
                    "discarded stale memory review for {} #{}",
                    job.session_id,
                    job.seq
                );
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    store
        .complete_preference_review(job.id)
        .map_err(|error| error.to_string())
}
