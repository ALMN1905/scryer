//! Operator-requested NFO generation for existing library files.

use crate::{
    AppError, AppResult, AppUseCase, JobKey, JobRun, JobRunRecord, JobRunStatus, JobTriggerSource,
    TitleMediaFile,
};
use scryer_domain::{
    Episode, MediaFacet, SeriesMovieLink, Title, TitleCredit, TitleRatingSummary, User,
};
use std::collections::BTreeSet;
use std::collections::HashMap;
use tokio::sync::Mutex;

#[derive(Default)]
pub(crate) struct NfoGenerationRuntime {
    pub worker: Mutex<()>,
    pub cancellations: Mutex<HashMap<String, (String, tokio_util::sync::CancellationToken)>>,
}

/// One bounded page of cataloged media and the episode and series-movie
/// records required to render its sidecars.
pub(crate) struct NfoPage {
    pub files: Vec<TitleMediaFile>,
    pub missing_files: usize,
    pub episodes_by_file: HashMap<String, Vec<String>>,
    pub episodes: HashMap<String, Episode>,
    pub links: HashMap<String, SeriesMovieLink>,
    pub next_cursor: Option<(String, String)>,
    pub _guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

/// Refuse ambiguous or incomplete mappings instead of writing misleading
/// metadata beside a media file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NfoRenderRefusal {
    MissingEpisodes,
    AmbiguousSeriesMovie,
    MissingSeriesMovie,
    WrongOwner,
}

/// Resolve the sidecar only for a cataloged file inside its recorded title
/// folder, and only when that folder is strictly inside a library root. The
/// derived destination must never be the media file itself.
#[allow(dead_code)]
pub(crate) fn owned_file_sidecar_path(
    title: &Title,
    file: &TitleMediaFile,
    roots: &[String],
) -> Option<std::path::PathBuf> {
    if file.title_id != title.id {
        return None;
    }
    let folder = title.folder_path.as_deref()?.trim();
    if folder.is_empty()
        || !roots
            .iter()
            .any(|root| crate::title_folder_rules::path_is_strictly_within(folder, root))
        || !crate::title_folder_rules::path_is_strictly_within(&file.file_path, folder)
    {
        return None;
    }
    let media_path = crate::stored_paths::stored_path_to_path_buf(&file.file_path);
    let sidecar = media_path.with_extension("nfo");
    (sidecar != media_path).then_some(sidecar)
}

#[allow(dead_code)]
pub(crate) fn render_file_sidecar(
    title: &Title,
    file: &TitleMediaFile,
    episode_ids: &[String],
    episodes: &HashMap<String, Episode>,
    links: &HashMap<String, SeriesMovieLink>,
    ratings: &TitleRatingSummary,
    credits: &[TitleCredit],
) -> Result<String, NfoRenderRefusal> {
    use crate::nfo::{
        NfoContext, render_episodes_nfo, render_movie_nfo, render_series_movie_episode_nfo,
    };
    if file.title_id != title.id {
        return Err(NfoRenderRefusal::WrongOwner);
    }
    let context = NfoContext {
        ratings: &ratings.external_ratings,
        credits,
        media_file: Some(file),
        date_added: chrono::DateTime::parse_from_rfc3339(&file.created_at)
            .ok()
            .map(|date| date.with_timezone(&chrono::Utc)),
    };
    if title.facet == MediaFacet::Movie {
        return Ok(render_movie_nfo(title, &context));
    }
    if !file.series_movie_link_ids.is_empty() {
        if file.series_movie_link_ids.len() != 1 {
            return Err(NfoRenderRefusal::AmbiguousSeriesMovie);
        }
        let link = links
            .get(&file.series_movie_link_ids[0])
            .ok_or(NfoRenderRefusal::MissingSeriesMovie)?;
        if link.series_title_id != title.id {
            return Err(NfoRenderRefusal::WrongOwner);
        }
        let linked_id = match (link.linked_episode_id.as_ref(), episode_ids) {
            (Some(id), _) => id,
            (None, [id]) => id,
            _ => return Err(NfoRenderRefusal::MissingEpisodes),
        };
        if !episode_ids.contains(linked_id) {
            return Err(NfoRenderRefusal::MissingEpisodes);
        }
        let linked_episode = episodes
            .get(linked_id)
            .ok_or(NfoRenderRefusal::MissingEpisodes)?;
        if linked_episode.title_id != title.id {
            return Err(NfoRenderRefusal::WrongOwner);
        }
        let token = crate::import_workflow::series_movie_season_episode_token(linked_episode)
            .ok_or(NfoRenderRefusal::MissingEpisodes)?;
        return Ok(render_series_movie_episode_nfo(
            &link.movie,
            &token,
            link.after_season,
            Some(&title.name),
            &context,
        ));
    }
    let mut episodes = crate::nfo::resolve_nfo_episodes(episode_ids, episodes)
        .ok_or(NfoRenderRefusal::MissingEpisodes)?;
    if episodes.iter().any(|episode| episode.title_id != title.id) {
        return Err(NfoRenderRefusal::WrongOwner);
    }
    let laid_out = scryer_domain::layout_placement(
        scryer_domain::LibraryNumbering::from_title_tags(&title.tags),
        &episodes.iter().collect::<Vec<_>>(),
    )
    .is_some();
    episodes.sort_by_key(|episode| {
        if let Some(layout) = episode.layout.as_ref().filter(|_| laid_out) {
            (
                layout.season_number,
                layout.episode_number,
                episode.id.clone(),
            )
        } else {
            (
                episode
                    .season_number
                    .as_deref()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(i32::MAX),
                episode
                    .episode_number
                    .as_deref()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(i32::MAX),
                episode.id.clone(),
            )
        }
    });
    Ok(render_episodes_nfo(title, &episodes, &context))
}

impl AppUseCase {
    /// Queue explicit NFO generation for the selected titles. Import-time
    /// sidecars continue to use their existing missing-only policy.
    pub async fn start_nfo_generation(
        &self,
        actor: &User,
        title_ids: Vec<String>,
        replace_existing: bool,
    ) -> AppResult<JobRun> {
        let titles = self.prepare_nfo_titles(actor, &title_ids).await?;
        let ids: Vec<_> = titles.iter().map(|title| title.id.clone()).collect();
        let library_ids = titles
            .iter()
            .map(|title| title.library_id.clone())
            .collect::<BTreeSet<_>>();
        let mut active = self.runtime.jobs.nfo_generation.cancellations.lock().await;
        if active.len() >= 16 {
            return Err(AppError::validation_refused(
                crate::error_reasons::jobs::NFO_QUEUE_FULL,
                "NFO generation queue is full",
            ));
        }
        let now = self.runtime.environment.now();
        let run = JobRunRecord {
            id: scryer_domain::Id::new().0,
            job_key: JobKey::NfoGeneration,
            operation_type: format!(
                "nfo_generation:{}:{}",
                library_ids.into_iter().collect::<Vec<_>>().join(","),
                ids.len()
            ),
            status: JobRunStatus::Running,
            trigger_source: JobTriggerSource::Manual,
            actor_user_id: Some(actor.id.clone()),
            progress_json: Some(serde_json::json!({"phase":"queued","completed":0}).to_string()),
            summary_json: None,
            summary_text: None,
            error_text: None,
            started_at: now,
            completed_at: None,
            created_at: now,
            updated_at: now,
            activity: Default::default(),
        };
        let run = self.services.events.job_runs.create_job_run(&run).await?;
        let token = tokio_util::sync::CancellationToken::new();
        active.insert(run.id.clone(), (actor.id.clone(), token.clone()));
        drop(active);
        let public_run = JobRun::from_record(&run, None);
        self.runtime
            .jobs
            .job_run_tracker
            .upsert_active_run(public_run.clone())
            .await;
        if let Err(error) = self
            .append_domain_event(crate::domain_events::new_job_run_domain_event(
                crate::DomainEventActor::from(actor),
                run.id.clone(),
                scryer_domain::DomainEventPayload::JobRunStarted(
                    scryer_domain::JobRunStartedEventData {
                        run_id: run.id.clone(),
                        job_key: run.job_key.as_str().into(),
                        operation_type: run.operation_type.clone(),
                        trigger_source: run.trigger_source.as_str().into(),
                    },
                ),
            ))
            .await
        {
            tracing::warn!(error = %error, run_id = %run.id, "could not record NFO generation start event");
        }
        let app = self.clone();
        let actor = actor.clone();
        self.restore_coordinator().spawn_task(async move {
            let id = run.id.clone();
            if let Err(error) = app
                .run_nfo_generation(&actor, run.clone(), ids, replace_existing, token)
                .await
            {
                tracing::error!(run_id = %id, error = %error, "NFO generation could not finish");
                let mut failed = run;
                failed.status = JobRunStatus::Failed;
                failed.completed_at = Some(app.runtime.environment.now());
                failed.updated_at = failed.completed_at.unwrap();
                failed.error_text =
                    Some("NFO generation interrupted; completed sidecars were retained".into());
                failed.summary_json = Some(serde_json::json!({"reason":error.validation_reason()}).to_string());
                match app.services.events.job_runs.update_job_run(&failed).await {
                    Ok(failed) => app.runtime.jobs.job_run_tracker.upsert_active_run(JobRun::from_record(&failed, None)).await,
                    Err(write_error) => tracing::error!(error = %write_error, run_id = %id, "could not record NFO generation failure"),
                }
            }
            app.runtime
                .jobs
                .nfo_generation
                .cancellations
                .lock()
                .await
                .remove(&id);
        });
        Ok(public_run)
    }

    pub async fn cancel_nfo_generation(&self, actor: &User, run_id: &str) -> AppResult<bool> {
        let active = self.runtime.jobs.nfo_generation.cancellations.lock().await;
        let Some((owner, token)) = active.get(run_id) else {
            return Ok(false);
        };
        if owner != &actor.id {
            return Err(AppError::unauthorized_reason(
                crate::error_reasons::jobs::ACTION_PERMISSION_DENIED,
                "NFO generation belongs to another user",
            ));
        }
        token.cancel();
        Ok(true)
    }

    async fn run_nfo_generation(
        &self,
        actor: &User,
        mut run: JobRunRecord,
        ids: Vec<String>,
        replace_existing: bool,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AppResult<()> {
        use crate::nfo::{NfoContext, NfoWriteMode, NfoWriteOutcome, render_tvshow_nfo, write_nfo};
        use scryer_domain::LibraryPermission;
        let runtime = &self.runtime.jobs.nfo_generation;
        let _worker = tokio::select! {
            guard = runtime.worker.lock() => Some(guard),
            _ = cancel.cancelled() => None,
        };
        let mut written = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        if _worker.is_some() {
            let _leases = self.acquire_nfo_leases(&ids).await?;
            let keys: Vec<_> = ids
                .iter()
                .flat_map(|id| [format!("title-delete:{id}"), format!("title-rename:{id}")])
                .collect();
            let _title_guards = self
                .runtime
                .jobs
                .interactive_operation_guards
                .try_acquire_many(&keys)
                .await
                .ok_or_else(|| {
                    AppError::validation_refused(
                        crate::error_reasons::jobs::NFO_ITEM_BUSY,
                        "a selected title is busy",
                    )
                })?;
            let titles = self.prepare_nfo_titles(actor, &ids).await?;
            let title_map: HashMap<_, _> = titles
                .into_iter()
                .map(|title| (title.id.clone(), title))
                .collect();
            let libraries = self
                .list_libraries_for_permission(actor, None, LibraryPermission::ManageTitles)
                .await?;
            let roots: HashMap<_, Vec<String>> = libraries
                .into_iter()
                .map(|library| {
                    (
                        library.id,
                        library.roots.into_iter().map(|root| root.path).collect(),
                    )
                })
                .collect();
            let ratings: HashMap<_, _> = self
                .services
                .catalog
                .titles
                .list_title_ratings(&ids)
                .await?
                .into_iter()
                .collect();
            let credits: HashMap<_, _> = self
                .services
                .catalog
                .titles
                .list_title_credits(&ids)
                .await?
                .into_iter()
                .collect();
            let mode = if replace_existing {
                NfoWriteMode::ReplaceExisting
            } else {
                NfoWriteMode::MissingOnly
            };
            for title in title_map
                .values()
                .filter(|title| title.facet != MediaFacet::Movie)
            {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(folder) = title.folder_path.as_deref() else {
                    failed += 1;
                    continue;
                };
                let Some(roots) = roots.get(&title.library_id) else {
                    failed += 1;
                    continue;
                };
                if !roots
                    .iter()
                    .any(|root| crate::title_folder_rules::path_is_strictly_within(folder, root))
                {
                    failed += 1;
                    continue;
                }
                let default_rating = TitleRatingSummary::default();
                let context = NfoContext {
                    ratings: &ratings
                        .get(&title.id)
                        .unwrap_or(&default_rating)
                        .external_ratings,
                    credits: credits
                        .get(&title.id)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                    media_file: None,
                    date_added: Some(title.created_at),
                };
                let content = render_tvshow_nfo(title, &context);
                let path = crate::stored_paths::stored_path_to_path_buf(folder).join("tvshow.nfo");
                match write_nfo(&path, &content, mode).await {
                    NfoWriteOutcome::Written => written += 1,
                    NfoWriteOutcome::SkippedExisting => skipped += 1,
                    NfoWriteOutcome::Failed => failed += 1,
                }
            }
            let mut cursor = (String::new(), String::new());
            while !cancel.is_cancelled() {
                let page = self.load_nfo_page(&ids, &cursor.0, &cursor.1).await?;
                let Some(next) = page.next_cursor else {
                    break;
                };
                failed += page.missing_files;
                for file in &page.files {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let Some(title) = title_map.get(&file.title_id) else {
                        failed += 1;
                        continue;
                    };
                    let Some(roots) = roots.get(&title.library_id) else {
                        failed += 1;
                        continue;
                    };
                    let Some(path) = owned_file_sidecar_path(title, file, roots) else {
                        failed += 1;
                        continue;
                    };
                    let default_rating = TitleRatingSummary::default();
                    let episode_ids = page
                        .episodes_by_file
                        .get(&file.id)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let content = match render_file_sidecar(
                        title,
                        file,
                        episode_ids,
                        &page.episodes,
                        &page.links,
                        ratings.get(&title.id).unwrap_or(&default_rating),
                        credits
                            .get(&title.id)
                            .map(Vec::as_slice)
                            .unwrap_or_default(),
                    ) {
                        Ok(content) => content,
                        Err(error) => {
                            tracing::warn!(?error, file_id = %file.id, "cannot render NFO for cataloged file");
                            failed += 1;
                            continue;
                        }
                    };
                    match write_nfo(&path, &content, mode).await {
                        NfoWriteOutcome::Written => written += 1,
                        NfoWriteOutcome::SkippedExisting => skipped += 1,
                        NfoWriteOutcome::Failed => failed += 1,
                    }
                }
                cursor = next;
                run.progress_json = Some(serde_json::json!({"phase":"writing","written":written,"skipped":skipped,"failed":failed}).to_string());
                run.updated_at = self.runtime.environment.now();
                run = self.services.events.job_runs.update_job_run(&run).await?;
                self.runtime
                    .jobs
                    .job_run_tracker
                    .upsert_active_run(JobRun::from_record(&run, None))
                    .await;
            }
        }
        let canceled = cancel.is_cancelled();
        run.status = if canceled || failed > 0 {
            JobRunStatus::Warning
        } else {
            JobRunStatus::Completed
        };
        run.completed_at = Some(self.runtime.environment.now());
        run.updated_at = run.completed_at.unwrap();
        run.summary_json = Some(serde_json::json!({"written":written,"skipped":skipped,"failed":failed,"canceled":canceled}).to_string());
        run.progress_json = run.summary_json.clone();
        run.summary_text = Some(format!(
            "NFOs: {written} written, {skipped} kept, {failed} failed"
        ));
        let run = self.services.events.job_runs.update_job_run(&run).await?;
        self.runtime
            .jobs
            .job_run_tracker
            .upsert_active_run(JobRun::from_record(&run, None))
            .await;
        if let Err(error) = self
            .append_domain_event(crate::domain_events::new_job_run_domain_event(
                crate::DomainEventActor::from(actor),
                run.id.clone(),
                scryer_domain::DomainEventPayload::JobRunCompleted(
                    scryer_domain::JobRunCompletedEventData {
                        run_id: run.id.clone(),
                        job_key: run.job_key.as_str().into(),
                        summary_text: run.summary_text.clone(),
                    },
                ),
            ))
            .await
        {
            tracing::warn!(error = %error, run_id = %run.id, "could not record NFO generation completion event");
        }
        Ok(())
    }
    #[allow(dead_code)]
    pub(crate) async fn load_nfo_page(
        &self,
        title_ids: &[String],
        after_title: &str,
        after_file: &str,
    ) -> AppResult<NfoPage> {
        let rows = self
            .services
            .library
            .media_files
            .nfo_generation_page(title_ids, after_title, after_file)
            .await?;
        let next_cursor = rows.last().cloned();
        let ids: Vec<_> = rows.into_iter().map(|(_, id)| id).collect();
        let keys: Vec<_> = ids.iter().map(|id| format!("media-file:{id}")).collect();
        let guards = self
            .runtime
            .jobs
            .interactive_operation_guards
            .try_acquire_many(&keys)
            .await
            .ok_or_else(|| {
                AppError::validation_refused(
                    crate::error_reasons::jobs::NFO_ITEM_BUSY,
                    "a selected file is busy",
                )
            })?;
        let files = self
            .services
            .library
            .media_files
            .list_media_files_by_ids(&ids)
            .await?;
        let missing_files = ids.len().saturating_sub(files.len());
        let episodes_by_file: HashMap<_, _> = self
            .services
            .library
            .media_files
            .list_file_episode_ids(&files)
            .await?
            .into_iter()
            .collect();
        let link_ids: Vec<_> = files
            .iter()
            .flat_map(|file| file.series_movie_link_ids.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let links: HashMap<_, _> = self
            .services
            .catalog
            .shows
            .get_series_movie_links_by_ids(&link_ids)
            .await?
            .into_iter()
            .map(|link| (link.id.clone(), link))
            .collect();
        let episode_ids: Vec<_> = episodes_by_file
            .values()
            .flat_map(|ids| ids.iter().cloned())
            .chain(
                links
                    .values()
                    .filter_map(|link| link.linked_episode_id.clone()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let episodes = self
            .services
            .catalog
            .shows
            .get_episodes_by_ids(&episode_ids)
            .await?
            .into_iter()
            .map(|episode| (episode.id.clone(), episode))
            .collect();
        Ok(NfoPage {
            files,
            missing_files,
            episodes_by_file,
            episodes,
            links,
            next_cursor,
            _guards: guards,
        })
    }

    /// Hold location leases for the selected titles through the write, so a
    /// concurrent location operation cannot move their files mid-generation.
    #[allow(dead_code)]
    pub(crate) async fn acquire_nfo_leases(
        &self,
        title_ids: &[String],
    ) -> AppResult<Vec<tokio::sync::OwnedRwLockReadGuard<()>>> {
        let results = self
            .acquire_location_title_mutations(
                &crate::location::ownership_guard::NFO_GENERATION_ENTRY,
                title_ids,
            )
            .await;
        results.into_iter().collect()
    }

    /// Validate and authorize the whole selection before any sidecar is
    /// written. A missing or inaccessible title refuses the entire request.
    #[allow(dead_code)]
    pub(crate) async fn prepare_nfo_titles(
        &self,
        actor: &User,
        title_ids: &[String],
    ) -> AppResult<Vec<Title>> {
        if title_ids.is_empty()
            || title_ids.len() > 1000
            || title_ids.iter().any(|id| id.trim().is_empty())
        {
            return Err(AppError::validation_refused(
                crate::error_reasons::jobs::NFO_SELECTION_REQUIRED,
                "select between 1 and 1000 titles",
            ));
        }
        let ids: Vec<_> = title_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let titles = self.get_titles_by_ids_for_management(actor, &ids).await?;
        if titles.len() != ids.len() {
            return Err(AppError::unauthorized_reason(
                crate::error_reasons::jobs::ACTION_PERMISSION_DENIED,
                "one or more selected titles are unavailable",
            ));
        }
        let disabled = self.disabled_facets().await?;
        if titles.iter().any(|title| disabled.contains(&title.facet)) {
            return Err(AppError::validation_refused(
                crate::error_reasons::settings::FACET_DISABLED,
                "a selected title belongs to a disabled facet",
            ));
        }
        Ok(titles)
    }
}
