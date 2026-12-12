//! Operator-requested NFO generation for existing library files.

use crate::{
    AppError, AppResult, AppUseCase, JobKey, JobRun, JobRunOutcome, JobRunRecord,
    JobRunRegistration, JobRunStatus, JobTriggerSource, TitleMediaFile,
};
use scryer_domain::{
    Episode, MediaFacet, SeriesMovieLink, Title, TitleCredit, TitleRatingSummary, User,
};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use tokio::sync::Mutex;

/// Why a title's row in an NFO run is not fully written. Stored in the run
/// summary; the web translates the code.
pub(crate) const NFO_RESULT_NO_FILES: &str = "no_files";
pub(crate) const NFO_RESULT_OUTSIDE_LIBRARY: &str = "outside_library";
pub(crate) const NFO_RESULT_WRITE_FAILED: &str = "write_failed";
pub(crate) const NFO_RESULT_RENDER_FAILED: &str = "render_failed";
/// The title or file was in use by another operation (a delete, rename or file change) when its turn came.
pub(crate) const NFO_RESULT_BUSY: &str = "busy";
/// A canceled run stopped before it got to this title.
pub(crate) const NFO_RESULT_NOT_REACHED: &str = "not_reached";
/// The title has cataloged files but no folder path to derive a sidecar location from.
pub(crate) const NFO_RESULT_NO_FOLDER: &str = "no_folder";
/// A file listed for the run was deleted before its turn.
pub(crate) const NFO_RESULT_FILE_GONE: &str = "file_gone";
/// The title folder or media file is cataloged but not on disk; nothing is created for it.
pub(crate) const NFO_RESULT_MISSING_ON_DISK: &str = "missing_on_disk";
/// The title was deleted, or the user lost access to it, after the run was queued.
pub(crate) const NFO_RESULT_UNAVAILABLE: &str = "unavailable";

#[derive(Default)]
struct NfoTitleResult {
    written: usize,
    skipped: usize,
    failed: usize,
    reasons: BTreeSet<&'static str>,
}

impl NfoTitleResult {
    fn record(&mut self, outcome: crate::nfo::NfoWriteOutcome) {
        match outcome {
            crate::nfo::NfoWriteOutcome::Written => self.written += 1,
            crate::nfo::NfoWriteOutcome::SkippedExisting => self.skipped += 1,
            crate::nfo::NfoWriteOutcome::Failed => self.fail(NFO_RESULT_WRITE_FAILED),
        }
    }

    fn fail(&mut self, reason: &'static str) {
        self.failed += 1;
        self.reasons.insert(reason);
    }
}

#[derive(Default)]
pub(crate) struct NfoGenerationRuntime {
    pub worker: Mutex<()>,
    /// Run id to the user who started it, the titles it covers, and its cancel token.
    pub cancellations: Mutex<HashMap<String, NfoRunCancellation>>,
}

/// The user who started a run, the titles it covers and its cancel token.
pub(crate) type NfoRunCancellation = (String, Vec<String>, tokio_util::sync::CancellationToken);

/// One bounded page of cataloged media and the episode and series-movie
/// records required to render its sidecars.
pub(crate) struct NfoPage {
    pub files: Vec<TitleMediaFile>,
    /// Title ids of the listed files that were deleted between the page query and the file lookup.
    pub missing_files: Vec<String>,
    pub episodes_by_file: HashMap<String, Vec<String>>,
    pub episodes: HashMap<String, Episode>,
    pub links: HashMap<String, SeriesMovieLink>,
    pub next_cursor: Option<(String, String)>,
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

/// Run totals: the per-title rows plus the failures no title can be named for.
fn nfo_totals(
    results: &HashMap<String, NfoTitleResult>,
    unattributed_failed: usize,
) -> (usize, usize, usize) {
    results.values().fold(
        (0, 0, unattributed_failed),
        |(written, skipped, failed), result| {
            (
                written + result.written,
                skipped + result.skipped,
                failed + result.failed,
            )
        },
    )
}

/// "Only missing" keeps an existing sidecar, so a run in that mode looks before it loads details or renders anything.
async fn nfo_kept_as_is(path: &std::path::Path, mode: crate::nfo::NfoWriteMode) -> bool {
    matches!(mode, crate::nfo::NfoWriteMode::MissingOnly)
        && crate::disk::Disk::process()
            .fingerprint(path.to_path_buf())
            .await
            .is_ok()
}

enum NfoTarget {
    Ready,
    Missing,
    Outside,
}

/// Number of titles whose ratings and credits are read together.
const NFO_DETAILS_BATCH: usize = 100;
/// Titles listed in a run's result. A library-wide problem would otherwise store a row per title.
const NFO_RESULT_ROWS_MAX: usize = 100;
/// The least time between two progress writes of a running job.
const NFO_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the cataloged media file is still on disk. One `stat` (links followed); the run never creates a sidecar for media that is
/// gone (the writers create missing parent folders).
async fn nfo_media_present(path: &std::path::Path) -> bool {
    crate::disk::Disk::process()
        .fingerprint_followed(path.to_path_buf())
        .await
        .is_ok()
}

/// Whether the folder a sidecar lands in exists and really lies, links resolved, strictly inside one of the library's
/// real roots. One `realpath` per folder: callers keep the verdict for the files that share it.
async fn check_nfo_folder(
    real_roots: Option<&[std::path::PathBuf]>,
    folder: &std::path::Path,
) -> NfoTarget {
    let Ok(real) = crate::disk::Disk::process()
        .canonicalize(folder.to_path_buf())
        .await
    else {
        return NfoTarget::Missing;
    };
    let inside = real_roots.is_some_and(|roots| {
        roots
            .iter()
            .any(|root| real != *root && real.starts_with(root))
    });
    if inside {
        NfoTarget::Ready
    } else {
        NfoTarget::Outside
    }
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
        let handle = self
            .register_job_run(
                JobRunRegistration::new(
                    JobKey::NfoGeneration,
                    JobTriggerSource::Manual,
                    crate::DomainEventActor::from(actor),
                )
                .operation_type(format!(
                    "nfo_generation:{}:{}",
                    library_ids.into_iter().collect::<Vec<_>>().join(","),
                    ids.len()
                ))
                .owner(Some(actor.id.clone()))
                .progress_json(Some(
                    serde_json::json!({"phase":"queued","completed":0}).to_string(),
                ))
                .cancellable(),
            )
            .await?;
        let token = handle.cancellation();
        active.insert(
            handle.id().to_string(),
            (actor.id.clone(), ids.clone(), token.clone()),
        );
        drop(active);
        let run = handle.record().clone();
        let public_run = self.registered_run_payload(&handle).await;
        let app = self.clone();
        let actor = actor.clone();
        self.restore_coordinator().spawn_task(async move {
            let id = run.id.clone();
            match app
                .run_nfo_generation(&actor, run, ids, replace_existing, token)
                .await
            {
                // The run stored its own end.
                Ok(()) => handle.release(),
                Err(error) => {
                    tracing::error!(run_id = %id, error = %error, "NFO generation could not finish");
                    let outcome = JobRunOutcome::Finished {
                        summary_text: Some(
                            "NFO generation interrupted; completed sidecars were retained".into(),
                        ),
                        summary_json: Some(
                            serde_json::json!({"reason":error.validation_reason()}).to_string(),
                        ),
                        library_scan_progress: None,
                        status: Some(JobRunStatus::Failed),
                    };
                    if let Err(write_error) = handle.finish(outcome).await {
                        tracing::error!(error = %write_error, run_id = %id, "could not record NFO generation failure");
                    }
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

    /// Cancel a run. The user who started it can; so can another user who may manage every title in it, as with
    /// a library scan.
    pub async fn cancel_nfo_generation(&self, actor: &User, run_id: &str) -> AppResult<bool> {
        let (owner, ids, token) = {
            let active = self.runtime.jobs.nfo_generation.cancellations.lock().await;
            let Some((owner, ids, token)) = active.get(run_id) else {
                return Ok(false);
            };
            (owner.clone(), ids.clone(), token.clone())
        };
        if owner != actor.id {
            // Titles deleted since the run was submitted do not count: the user must manage every title that is
            // still there.
            let unique: Vec<String> = ids
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let allowed: BTreeSet<String> = self
                .authorized_library_ids(actor, None, scryer_domain::LibraryPermission::ManageTitles)
                .await?
                .into_iter()
                .collect();
            // Only the library of each title is needed.
            let existing = self
                .services
                .catalog
                .titles
                .list_library_ids_for_titles(&unique)
                .await?;
            if allowed.is_empty()
                || existing
                    .iter()
                    .any(|(_, library_id)| !allowed.contains(library_id))
            {
                return Err(AppError::unauthorized_reason(
                    crate::error_reasons::jobs::ACTION_PERMISSION_DENIED,
                    "NFO generation covers titles this user cannot manage",
                ));
            }
        }
        if !self.request_job_run_cancel(run_id).await? {
            token.cancel();
        }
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
        use crate::nfo::{NfoContext, NfoWriteMode, render_tvshow_nfo, write_nfo};
        use scryer_domain::LibraryPermission;
        let runtime = &self.runtime.jobs.nfo_generation;
        let _worker = tokio::select! {
            guard = runtime.worker.lock() => Some(guard),
            _ = cancel.cancelled() => None,
        }
        // Both can be ready at once (a run canceled while it waited): a canceled run does not start.
        .filter(|_| !cancel.is_cancelled());
        // Failures no title can be named for; everything else is per title.
        let mut failed = 0usize;
        // Set when every page was worked: a cancel that arrives after that does not make a finished run "canceled".
        let mut completed = false;
        let mut last_progress = std::time::Instant::now();
        let mut results: HashMap<String, NfoTitleResult> = HashMap::new();
        let mut names: HashMap<String, String> = HashMap::new();
        if _worker.is_some() {
            // The titles are checked again now: a run that waited behind another one still writes for the titles
            // that remain available, and the others show a reason.
            // Jobs outlive the request's authorization snapshot: the user is read again, so a grant removed or an
            // account disabled while the run waited is seen here.
            let fresh_actor = match self.services.identity.users.get_by_id(&actor.id).await? {
                Some(user) if user.login_status() == scryer_domain::UserLoginStatus::Enabled => {
                    Some(self.attach_user_authorization(user).await?)
                }
                _ => None,
            };
            let actor = fresh_actor.as_ref().unwrap_or(actor);
            let (titles, unavailable) = match &fresh_actor {
                Some(fresh) => self.available_nfo_titles(fresh, &ids).await?,
                None => (Vec::new(), ids.clone()),
            };
            // Sorted once: the paging query walks the titles in this order.
            let mut ids: Vec<String> = titles.iter().map(|title| title.id.clone()).collect();
            ids.sort_unstable();
            let title_map: HashMap<_, _> = titles
                .into_iter()
                .map(|title| (title.id.clone(), title))
                .collect();
            names = title_map
                .values()
                .map(|title| (title.id.clone(), title.name.clone()))
                .collect();
            for id in unavailable {
                results
                    .entry(id.clone())
                    .or_default()
                    .fail(NFO_RESULT_UNAVAILABLE);
                names.insert(id.clone(), id);
            }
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
            // Where each root really is, so a link inside the library cannot send a write outside it.
            let mut real_roots: HashMap<String, Vec<std::path::PathBuf>> = HashMap::new();
            for (library_id, library_roots) in &roots {
                let mut resolved = Vec::new();
                for root in library_roots {
                    if let Ok(real) = crate::disk::Disk::process()
                        .canonicalize(crate::stored_paths::stored_path_to_path_buf(root))
                        .await
                    {
                        resolved.push(real);
                    }
                }
                real_roots.insert(library_id.clone(), resolved);
            }
            let mode = if replace_existing {
                NfoWriteMode::ReplaceExisting
            } else {
                NfoWriteMode::MissingOnly
            };
            let mut series: Vec<&Title> = title_map
                .values()
                .filter(|title| title.facet != MediaFacet::Movie)
                .collect();
            series.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            'series: for chunk in series.chunks(NFO_DETAILS_BATCH) {
                if cancel.is_cancelled() {
                    break;
                }
                if last_progress.elapsed() >= NFO_PROGRESS_INTERVAL {
                    last_progress = std::time::Instant::now();
                    let (written, skipped, failed_so_far) = nfo_totals(&results, failed);
                    run.progress_json = Some(serde_json::json!({"phase":"writing","written":written,"skipped":skipped,"failed":failed_so_far}).to_string());
                    run.updated_at = self.runtime.environment.now();
                    run = self.services.events.job_runs.update_job_run(&run).await?;
                    self.runtime
                        .jobs
                        .job_run_tracker
                        .upsert_active_run(JobRun::from_record(&run, None))
                        .await;
                }
                // Ratings and credits are read once for each batch of titles, so memory stays bounded by the batch.
                let chunk_ids: Vec<String> = chunk.iter().map(|title| title.id.clone()).collect();
                let (ratings, credits) = self.nfo_titles_details(&chunk_ids).await?;
                let leases = self.nfo_batch_leases(&chunk_ids).await?;
                let default_rating = TitleRatingSummary::default();
                for title in chunk {
                    if cancel.is_cancelled() {
                        break 'series;
                    }
                    let result = results.entry(title.id.clone()).or_default();
                    // A title with no folder has no files yet: nothing to write, and nothing went wrong.
                    let Some(folder) = title
                        .folder_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|folder| !folder.is_empty())
                    else {
                        continue;
                    };
                    let inside = roots.get(&title.library_id).is_some_and(|roots| {
                        roots.iter().any(|root| {
                            crate::title_folder_rules::path_is_strictly_within(folder, root)
                        })
                    });
                    if !inside {
                        result.fail(NFO_RESULT_OUTSIDE_LIBRARY);
                        continue;
                    }
                    let folder_path = crate::stored_paths::stored_path_to_path_buf(folder);
                    // The guards come first: the folder is checked while a delete or rename cannot finish
                    // between the check and the write.
                    let Some(_guards) = self.nfo_item_guards(&title.id, None).await else {
                        result.fail(NFO_RESULT_BUSY);
                        continue;
                    };
                    if !matches!(leases.get(&title.id), Some(Some(_))) {
                        result.fail(NFO_RESULT_BUSY);
                        continue;
                    }
                    match check_nfo_folder(
                        real_roots.get(&title.library_id).map(Vec::as_slice),
                        &folder_path,
                    )
                    .await
                    {
                        NfoTarget::Ready => {}
                        NfoTarget::Missing => {
                            result.fail(NFO_RESULT_MISSING_ON_DISK);
                            continue;
                        }
                        NfoTarget::Outside => {
                            result.fail(NFO_RESULT_OUTSIDE_LIBRARY);
                            continue;
                        }
                    }
                    let path = folder_path.join("tvshow.nfo");
                    if nfo_kept_as_is(&path, mode).await {
                        result.skipped += 1;
                        continue;
                    }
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
                    result.record(write_nfo(&path, &content, mode).await);
                }
            }
            // Folders already resolved for the title being processed: the files of a title mostly share a folder, so
            // each one is resolved once.
            let mut checked_title = String::new();
            let mut checked_dirs: HashMap<std::path::PathBuf, NfoTarget> = HashMap::new();
            let default_rating = TitleRatingSummary::default();
            let mut cursor = (String::new(), String::new());
            while !cancel.is_cancelled() {
                let page = self.load_nfo_page(&ids, &cursor.0, &cursor.1).await?;
                let Some(next) = page.next_cursor else {
                    completed = true;
                    break;
                };
                for title_id in &page.missing_files {
                    match title_map.get(title_id) {
                        Some(title) => results
                            .entry(title.id.clone())
                            .or_default()
                            .fail(NFO_RESULT_FILE_GONE),
                        None => failed += 1,
                    }
                }
                // Ratings and credits for the titles of this page only, in one read each.
                let page_titles: Vec<String> = page
                    .files
                    .iter()
                    .map(|file| file.title_id.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let (ratings, credits) = self.nfo_titles_details(&page_titles).await?;
                let leases = self.nfo_batch_leases(&page_titles).await?;
                for file in &page.files {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let Some(title) = title_map.get(&file.title_id) else {
                        failed += 1;
                        continue;
                    };
                    if checked_title != title.id {
                        checked_title = title.id.clone();
                        checked_dirs.clear();
                    }
                    let result = results.entry(title.id.clone()).or_default();
                    if title
                        .folder_path
                        .as_deref()
                        .is_none_or(|folder| folder.trim().is_empty())
                    {
                        result.fail(NFO_RESULT_NO_FOLDER);
                        continue;
                    }
                    let Some(path) = roots
                        .get(&title.library_id)
                        .and_then(|roots| owned_file_sidecar_path(title, file, roots))
                    else {
                        result.fail(NFO_RESULT_OUTSIDE_LIBRARY);
                        continue;
                    };
                    // The guards come first: the file and its folder are checked while a delete or rename cannot
                    // finish between the check and the write.
                    let Some(_guards) = self.nfo_item_guards(&title.id, Some(&file.id)).await
                    else {
                        result.fail(NFO_RESULT_BUSY);
                        continue;
                    };
                    if !matches!(leases.get(&title.id), Some(Some(_))) {
                        result.fail(NFO_RESULT_BUSY);
                        continue;
                    }
                    let media_path = crate::stored_paths::stored_path_to_path_buf(&file.file_path);
                    if !nfo_media_present(&media_path).await {
                        result.fail(NFO_RESULT_MISSING_ON_DISK);
                        continue;
                    }
                    if let Some(parent) = path.parent() {
                        if !checked_dirs.contains_key(parent) {
                            let verdict = check_nfo_folder(
                                real_roots.get(&title.library_id).map(Vec::as_slice),
                                parent,
                            )
                            .await;
                            checked_dirs.insert(parent.to_path_buf(), verdict);
                        }
                        match checked_dirs.get(parent) {
                            Some(NfoTarget::Ready) => {}
                            Some(NfoTarget::Missing) => {
                                result.fail(NFO_RESULT_MISSING_ON_DISK);
                                continue;
                            }
                            _ => {
                                result.fail(NFO_RESULT_OUTSIDE_LIBRARY);
                                continue;
                            }
                        }
                    }
                    if nfo_kept_as_is(&path, mode).await {
                        result.skipped += 1;
                        continue;
                    }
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
                            result.fail(NFO_RESULT_RENDER_FAILED);
                            continue;
                        }
                    };
                    result.record(write_nfo(&path, &content, mode).await);
                }
                cursor = next;
                let (written, skipped, failed_so_far) = nfo_totals(&results, failed);
                // Progress is written at a bounded rate, not once per page: a run over many thousands of files
                // would otherwise write the job run hundreds of times. The final state is always written below.
                if last_progress.elapsed() >= NFO_PROGRESS_INTERVAL {
                    last_progress = std::time::Instant::now();
                    run.progress_json = Some(serde_json::json!({"phase":"writing","written":written,"skipped":skipped,"failed":failed_so_far}).to_string());
                    run.updated_at = self.runtime.environment.now();
                    run = self.services.events.job_runs.update_job_run(&run).await?;
                    self.runtime
                        .jobs
                        .job_run_tracker
                        .upsert_active_run(JobRun::from_record(&run, None))
                        .await;
                }
            }
        }
        let canceled = cancel.is_cancelled() && !completed;
        let (written, skipped, failed) = nfo_totals(&results, failed);
        // A selected title with no file and no folder of its own counts as `no_files` (or `not_reached`).
        let mut rows = names
            .into_iter()
            .map(|(id, name)| {
                let mut result = results.remove(&id).unwrap_or_default();
                if result.written + result.skipped + result.failed == 0 {
                    result.reasons.insert(if canceled {
                        NFO_RESULT_NOT_REACHED
                    } else {
                        NFO_RESULT_NO_FILES
                    });
                }
                (name, id, result)
            })
            .collect::<Vec<_>>();
        // Also counts the titles of a run canceled before it named any.
        let titles_total = rows.len().max(ids.iter().collect::<BTreeSet<_>>().len());
        // Only a title with a failure or a reason gets a row, and at most NFO_RESULT_ROWS_MAX of them: a library-wide
        // problem (a read-only disk, say) must not make the run record as large as the library. Every title is still
        // counted: the totals above, and `reasonTitles` here (reason -> number of titles), cover them all.
        let mut reason_titles: BTreeMap<&str, usize> = BTreeMap::new();
        if rows.is_empty() && canceled {
            // Canceled while queued: no title was named, none was reached.
            reason_titles.insert(NFO_RESULT_NOT_REACHED, titles_total);
        }
        rows.retain(|(_, _, result)| {
            let notable = result.failed > 0 || !result.reasons.is_empty();
            for reason in &result.reasons {
                *reason_titles.entry(reason).or_default() += 1;
            }
            notable
        });
        // Failures first, so a run with many informational rows (no files, not reached) never hides a failure.
        rows.sort_by(|a, b| (a.2.failed == 0, &a.0, &a.1).cmp(&(b.2.failed == 0, &b.0, &b.1)));
        let titles_omitted = rows.len().saturating_sub(NFO_RESULT_ROWS_MAX);
        rows.truncate(NFO_RESULT_ROWS_MAX);
        let titles = rows
            .into_iter()
            .map(|(name, id, result)| {
                serde_json::json!({
                    "titleId": id,
                    "name": name,
                    "written": result.written,
                    "skipped": result.skipped,
                    "failed": result.failed,
                    "reasons": result.reasons,
                })
            })
            .collect::<Vec<_>>();
        run.status = if canceled || failed > 0 {
            JobRunStatus::Warning
        } else {
            JobRunStatus::Completed
        };
        run.completed_at = Some(self.runtime.environment.now());
        run.updated_at = run.completed_at.unwrap();
        run.progress_json = Some(serde_json::json!({"written":written,"skipped":skipped,"failed":failed,"canceled":canceled}).to_string());
        run.summary_json = Some(serde_json::json!({"written":written,"skipped":skipped,"failed":failed,"canceled":canceled,"titlesTotal":titles_total,"titlesOmitted":titles_omitted,"reasonTitles":reason_titles,"titles":titles}).to_string());
        run.summary_text = Some(format!(
            "NFOs: {written} written, {skipped} kept, {failed} failed"
        ));
        // A run that is finished can no longer be canceled: the entry goes before the final state is published.
        runtime.cancellations.lock().await.remove(&run.id);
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
        let ids: Vec<_> = rows.iter().map(|(_, id)| id.clone()).collect();
        let mut files = self
            .services
            .library
            .media_files
            .list_media_files_by_ids(&ids)
            .await?;
        // The lookup has no order of its own: the page is worked in (title, file) order, so the files of a title
        // are together and its folders are resolved once.
        let position: HashMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), index))
            .collect();
        files.sort_by_key(|file| {
            position
                .get(file.id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
        let found: BTreeSet<&str> = files.iter().map(|file| file.id.as_str()).collect();
        let missing_files: Vec<String> = rows
            .iter()
            .filter(|(_, id)| !found.contains(id.as_str()))
            .map(|(title, _)| title.clone())
            .collect();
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
        })
    }

    /// The stored ratings and credits of a bounded batch of titles, in one read each.
    async fn nfo_titles_details(
        &self,
        title_ids: &[String],
    ) -> AppResult<(
        HashMap<String, TitleRatingSummary>,
        HashMap<String, Vec<TitleCredit>>,
    )> {
        let ratings = self
            .services
            .catalog
            .titles
            .list_title_ratings(title_ids)
            .await?
            .into_iter()
            .collect();
        let credits = self
            .services
            .catalog
            .titles
            .list_title_credits(title_ids)
            .await?
            .into_iter()
            .collect();
        Ok((ratings, credits))
    }

    /// Reserve a title (and one of its files) for the length of one sidecar write, so a delete, rename or file change
    /// that is already under way is not written over and does not have to wait for the run. `None` when it is in use.
    async fn nfo_item_guards(
        &self,
        title_id: &str,
        file_id: Option<&str>,
    ) -> Option<Vec<tokio::sync::OwnedMutexGuard<()>>> {
        let mut keys = vec![
            format!("title-delete:{title_id}"),
            format!("title-rename:{title_id}"),
        ];
        keys.extend(file_id.map(|id| format!("media-file:{id}")));
        self.runtime
            .jobs
            .interactive_operation_guards
            .try_acquire_many(&keys)
            .await
    }

    /// Location leases for a batch of titles, from one read of the location store. A title a location operation holds
    /// maps to `None` (its items are reported `busy`); any other failure ends the run, it is not a busy title. The
    /// caller holds the leases while it works on the batch, so a location operation waits for a batch, not for the run.
    async fn nfo_batch_leases(
        &self,
        title_ids: &[String],
    ) -> AppResult<HashMap<String, Option<tokio::sync::OwnedRwLockReadGuard<()>>>> {
        let results = self
            .acquire_location_title_mutations(
                &crate::location::ownership_guard::NFO_GENERATION_ENTRY,
                title_ids,
            )
            .await;
        let mut leases = HashMap::with_capacity(title_ids.len());
        for (title_id, result) in title_ids.iter().zip(results) {
            match result {
                Ok(lease) => {
                    leases.insert(title_id.clone(), Some(lease));
                }
                Err(AppError::LocationOperationBusy(_)) => {
                    leases.insert(title_id.clone(), None);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(leases)
    }

    /// The selected titles that can still be written for when a run starts, and the ids that cannot: deleted, no longer
    /// manageable by the user, or in a disabled facet. Submission refuses the whole selection instead.
    async fn available_nfo_titles(
        &self,
        actor: &User,
        title_ids: &[String],
    ) -> AppResult<(Vec<Title>, Vec<String>)> {
        let ids: Vec<_> = title_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let found = self.get_titles_by_ids_for_management(actor, &ids).await?;
        let disabled = self.disabled_facets().await?;
        let titles: Vec<Title> = found
            .into_iter()
            .filter(|title| !disabled.contains(&title.facet))
            .collect();
        let have: BTreeSet<_> = titles.iter().map(|title| title.id.clone()).collect();
        let unavailable = ids.into_iter().filter(|id| !have.contains(id)).collect();
        Ok((titles, unavailable))
    }

    /// Validate and authorize the whole selection before any sidecar is
    /// written. A missing or inaccessible title refuses the entire request.
    pub(crate) async fn prepare_nfo_titles(
        &self,
        actor: &User,
        title_ids: &[String],
    ) -> AppResult<Vec<Title>> {
        if title_ids.is_empty() || title_ids.iter().any(|id| id.trim().is_empty()) {
            return Err(AppError::validation_refused(
                crate::error_reasons::jobs::NFO_SELECTION_REQUIRED,
                "select at least one title",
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
