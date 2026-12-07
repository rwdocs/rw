//! Site loading, caching, and rendering orchestration.
//!
//! This module provides [`Site`], the main entry point for the crate. See
//! the [crate-level docs](crate) for an overview of sections, virtual pages,
//! and the lazy reload pattern.

use parking_lot::{Mutex, RwLock};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::page::{
    PageRenderResult, PageRenderer, PageRendererConfig, RenderError, SearchDocument,
};
use crate::path::{PageIncludes, included_files, linked_downloads};
use crate::site_state::{Navigation, PageEntry, SectionEntry, SiteState, SiteStateBuilder};
use rw_cache::Cache;
use rw_diagrams::{Entity, SiteModel};
use rw_error::error_chain;
use rw_meta::Meta;
use rw_renderer::encode_url_path;
use rw_storage::{PageText, Storage, StorageError, download_content_type};

/// Failure to load navigation for a requested scope.
#[derive(Debug, thiserror::Error)]
pub enum NavigationError {
    /// No section matches the supplied ref.
    #[error("Section not found: {0}")]
    SectionNotFound(String),
    /// The site could not be loaded.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Get the depth of a URL path.
///
/// Examples:
/// - `""` -> 0 (root)
/// - `"guide"` -> 1
/// - `"domain/billing"` -> 2
fn url_depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.matches('/').count() + 1
    }
}

impl SiteModel for SiteState {
    fn entity(&self, kind: &str, name: &str) -> Option<Entity> {
        let candidates = self.find_sections_by_name(name);
        let mut matching = candidates.iter().copied().filter(|(_, s)| s.kind == kind);
        let (section_path, section) = matching.next()?;

        if matching.any(|(_, s)| s.namespace != section.namespace) {
            tracing::warn!(
                kind = %kind,
                name = %name,
                candidates = %candidates
                    .iter()
                    .filter(|(_, s)| s.kind == kind)
                    .map(|(path, s)| format!("{s} (/{path})"))
                    .collect::<Vec<_>>()
                    .join(", "),
                "ambiguous diagram metadata include: lookup does not specify a namespace; use distinct explicit names"
            );
        }

        let document = self.get_page(section_path);
        let has_content = document.is_some_and(|d| d.has_content);

        // A service takes its own name; every other kind takes its page title,
        // falling back to the section path when the section has no page.
        let title = if kind == "service" {
            name.to_owned()
        } else {
            document.map_or_else(|| section_path.to_owned(), |d| d.meta.title.clone())
        };

        Some(Entity {
            title,
            description: document.and_then(|d| d.meta.description.clone()),
            url_path: has_content.then(|| format!("/{}", encode_url_path(section_path))),
        })
    }
}

/// Scans on the first lookup, so a render with no metadata include pays no scan.
impl SiteModel for Site {
    fn entity(&self, kind: &str, name: &str) -> Option<Entity> {
        self.reload_if_needed().ok()?.entity(kind, name)
    }
}

/// Manages the document hierarchy and renders pages on demand.
///
/// `Site` scans documents from a [`Storage`] backend, builds a tree of
/// parent/child page relationships, and renders markdown to HTML through
/// an internal page renderer. Results are cached so repeated requests
/// for the same page are fast.
///
/// Callers typically wrap `Site` in `Arc` and share it across threads.
/// All public methods use internal synchronization — no external locking
/// is required.
///
/// # Lazy reload
///
/// `Site` does not re-scan storage on every request. Call
/// [`invalidate`](Self::invalidate) to mark the cached site structure as
/// stale; the next read method ([`navigation`](Self::navigation),
/// [`render`](Self::render), etc.) will reload from storage before
/// returning. Concurrent readers see the previous snapshot until the
/// reload completes.
///
/// # Examples
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
/// use std::path::PathBuf;
/// use rw_site::{Site, PageRendererConfig};
/// use rw_cache::NullCache;
/// use rw_storage_fs::FsStorage;
///
/// let storage = Arc::new(FsStorage::new(PathBuf::from("."), PathBuf::from("docs")));
/// let site = Arc::new(Site::new(
///     storage,
///     Arc::new(NullCache),
///     PageRendererConfig::default(),
/// ));
///
/// // First call triggers a scan of the storage backend
/// let nav = site.navigation(None)?;
///
/// // Render a page — cached on second call if the source file hasn't changed
/// let result = site.render("guide")?;
/// assert!(result.has_content);
/// # Ok(())
/// # }
/// ```
pub struct Site {
    storage: Arc<dyn Storage>,
    /// Bumped by every invalidation.
    generation: AtomicU64,
    /// Mutex for serializing reload operations.
    reload_lock: Mutex<()>,
    /// Current site snapshot (atomically swappable).
    current_snapshot: RwLock<Arc<SiteState>>,
    /// The `generation` value that the currently-installed snapshot satisfies.
    /// The cache is fresh iff `loaded_generation == generation`. Initialized to
    /// `u64::MAX` (a sentinel meaning "never loaded") so the fast path always
    /// misses until the first successful load stamps a real generation.
    loaded_generation: AtomicU64,
    /// Page rendering pipeline.
    renderer: PageRenderer,
    log_warnings: bool,
    /// Bumped by every [`invalidate_links`](Self::invalidate_links).
    link_edits: AtomicU64,
    linked_files: Mutex<Option<LinkedFiles>>,
}

/// The downloads the pages of `snapshot` link to, read at `link_edits`.
struct LinkedFiles {
    snapshot: Arc<SiteState>,
    link_edits: u64,
    files: HashSet<String>,
}

impl Site {
    /// Creates a new site backed by the given storage and cache.
    ///
    /// The site starts empty — no storage scan happens until the first read
    /// method is called. Pass [`NullCache`](rw_cache::NullCache) to disable
    /// caching entirely.
    #[must_use]
    pub fn new(
        storage: Arc<dyn Storage>,
        cache: Arc<dyn Cache>,
        config: PageRendererConfig,
    ) -> Self {
        let initial_snapshot = Arc::new(SiteStateBuilder::default().build());
        let renderer = PageRenderer::new(Arc::clone(&storage), cache, config);

        Self {
            storage,
            generation: AtomicU64::new(0),
            reload_lock: Mutex::new(()),
            current_snapshot: RwLock::new(initial_snapshot),
            loaded_generation: AtomicU64::new(u64::MAX),
            renderer,
            log_warnings: false,
            link_edits: AtomicU64::new(0),
            linked_files: Mutex::new(None),
        }
    }

    /// Logs each of the [`warnings`](Self::warnings) once, when a reload finds it.
    #[must_use]
    pub fn with_warning_logs(mut self) -> Self {
        self.log_warnings = true;
        self
    }

    /// Renders no diagrams and doesn't warn that a lone diagram file went
    /// unrendered: something else renders them later, from what is published.
    /// The warnings differ, so don't share its cache with another site.
    #[must_use]
    pub fn with_deferred_diagrams(mut self) -> Self {
        self.renderer.diagrams_deferred = true;
        self
    }

    fn snapshot(&self) -> Arc<SiteState> {
        Arc::clone(&self.current_snapshot.read())
    }

    /// Returns the navigation tree scoped to a section.
    ///
    /// Pass `None` for root navigation, or a
    /// [section ref](crate#sections-and-scoped-navigation) (e.g.,
    /// `"domain:default/billing"`) to get that section's children.
    /// Triggers a reload on first call or after [`invalidate`](Self::invalidate).
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::SectionNotFound`] if the supplied ref does
    /// not resolve, or [`NavigationError::Storage`] if the initial load fails.
    /// After a reload failure, the lookup uses the last available snapshot.
    pub fn navigation(&self, section_ref: Option<&str>) -> Result<Navigation, NavigationError> {
        let snapshot = self.reload_if_needed()?;
        let scope_path = match section_ref {
            None => "",
            Some(section_ref) => snapshot
                .sections()
                .find_by_ref(section_ref)
                .ok_or_else(|| NavigationError::SectionNotFound(section_ref.to_owned()))?,
        };
        Ok(snapshot.navigation(scope_path))
    }

    /// Returns every section in the site as a flat list — the unscoped
    /// counterpart to [`navigation`](Self::navigation).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails (storage
    /// unreachable). Subsequent reload failures are logged and stale data is
    /// returned instead.
    pub fn list_sections(&self) -> Result<Vec<SectionEntry>, StorageError> {
        Ok(self.reload_if_needed()?.list_sections())
    }

    /// Returns every document (page) in the site, each carrying its site path,
    /// its `(section_ref, subpath)` key, its full section anchors chain, its
    /// title, and its last-modified `mtime` — the per-page counterpart to
    /// [`list_sections`](Self::list_sections).
    ///
    /// This method owns storage and fills each `mtime` from [`Storage::mtime`],
    /// falling back to `0.0` when the mtime is unknown.
    ///
    /// # Performance
    ///
    /// The per-page `mtime` lookup cost depends on the storage backend and its
    /// mtime source. On S3 it is an in-memory map lookup (the manifest's mtimes,
    /// loaded once at scan time), so this stays O(pages). On a filesystem
    /// backend in the default filesystem-mtime mode it is a plain `stat` — also
    /// cheap. It is costly only for a filesystem backend in git-mtime mode
    /// (e.g. `createSite` with `mtimeSource: "git"`), where each `mtime` reads
    /// and hashes the file, and the first lookup of a file at a given HEAD
    /// walks commit history back to its last change — so a first listing over
    /// a large git-backed tree with deep history should prefer S3 or the
    /// filesystem mtime source.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails (storage
    /// unreachable). Subsequent reload failures are logged and stale data is
    /// returned instead.
    pub fn list_pages(&self) -> Result<Vec<PageEntry>, StorageError> {
        Ok(self
            .reload_if_needed()?
            .list_pages(|path| self.storage.mtime(path).unwrap_or(0.0)))
    }

    /// Returns `(section_ref, subpath)` for the section that contains
    /// `page_path`.
    ///
    /// `subpath` is the page path relative to its section root (empty for the
    /// section root itself, the full path for pages outside any explicit
    /// section). Computed in the same walk as the section ref, so the two are
    /// always consistent.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn section_location(&self, page_path: &str) -> Result<(String, String), StorageError> {
        Ok(self.reload_if_needed()?.section_location(page_path))
    }

    /// Inverse of [`section_location`](Self::section_location): the page URL
    /// path for a `(section_ref, subpath)` pair, or `None` if no section has
    /// that ref.
    ///
    /// Like `section_location`, this triggers a reload on the first call so an
    /// explicit section's ref resolves even when nothing has loaded the site
    /// yet — the empty initial snapshot carries only the implicit root, so a
    /// snapshot-only read would miss every explicit section and wrongly return
    /// `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the site has never loaded and loading it
    /// fails. A failure to *re*load an already-loaded site is not an error: the
    /// stale snapshot is kept and resolved against.
    pub fn page_path_for(
        &self,
        section_ref: &str,
        subpath: &str,
    ) -> Result<Option<String>, StorageError> {
        Ok(self.reload_if_needed()?.page_path_for(section_ref, subpath))
    }

    /// The key the comment store files `page_path`'s comments under, the
    /// `documentId` of its page response.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn document_id(&self, page_path: &str) -> Result<String, StorageError> {
        Ok(self.reload_if_needed()?.document_id(page_path))
    }

    /// Inverse of [`document_id`](Self::document_id): the page path, or `None`
    /// if no section has the key's ref. The page itself may not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn page_for_document_id(&self, document_id: &str) -> Result<Option<String>, StorageError> {
        Ok(self.reload_if_needed()?.page_for_document_id(document_id))
    }

    /// Returns `true` if a page exists at `path`, including a virtual page
    /// with no markdown body.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn has_page(&self, path: &str) -> Result<bool, StorageError> {
        Ok(self.reload_if_needed()?.get_page(path).is_some())
    }

    /// Returns `true` if a page exists at `path` or below it.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn has_page_under(&self, path: &str) -> Result<bool, StorageError> {
        Ok(self.reload_if_needed()?.has_page_under(path))
    }

    /// The URL path of the page read from `source_path`; see
    /// [`rw_storage::Document::source`] for its form.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn page_for_source(&self, source_path: &str) -> Result<Option<String>, StorageError> {
        let snapshot = self.reload_if_needed()?;
        Ok(snapshot.page_at_source(source_path).map(|d| d.path.clone()))
    }

    /// Returns the problems found while building the site, such as a source
    /// file left out or a `pages` entry with no matching child.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub fn warnings(&self) -> Result<Vec<String>, StorageError> {
        Ok(self.reload_if_needed()?.warnings().to_vec())
    }

    /// Returns a page's metadata from the current cached snapshot, or `None`
    /// if the page does not exist.
    ///
    /// Unlike other methods, this does **not** trigger a reload — it reads
    /// whatever snapshot is currently in memory, so a caller can compare it
    /// against a fresh storage event before invalidating.
    #[must_use]
    pub fn page_meta(&self, path: &str) -> Option<Arc<Meta>> {
        self.snapshot().get_page(path).map(|p| Arc::clone(&p.meta))
    }

    /// The markdown file the page at `path` is read from (see
    /// [`rw_storage::Document::source`]), from the current snapshot without
    /// reloading, like [`page_meta`](Self::page_meta).
    #[must_use]
    pub fn page_source(&self, path: &str) -> Option<String> {
        self.snapshot().get_page(path)?.source.clone()
    }

    /// Returns the current snapshot, reloading from storage if stale.
    ///
    /// Validity is derived, not stored: the installed snapshot is fresh iff
    /// `loaded_generation == generation`. The fast path is two atomic loads;
    /// the slow path serializes reloads behind `reload_lock`.
    ///
    /// On the **initial** load, storage errors propagate to the caller so that
    /// misconfigured storage is surfaced immediately (and `loaded_generation`
    /// stays at its sentinel, so the next reader retries). On subsequent
    /// reloads, a scan error is logged and the previous snapshot is kept; the
    /// snapshot is re-stamped to `pre_scan` so later reads ride the fast path
    /// instead of hot-looping an unreachable backend — unless an
    /// [`invalidate`](Self::invalidate) raced the failing scan, in which case
    /// `generation` has already moved past `pre_scan` and the next reader
    /// retries instead of swallowing the signal.
    ///
    /// Because a reloader only ever stamps `loaded_generation` to the
    /// `generation` it observed *before* scanning, an `invalidate()` that races
    /// an in-flight scan can never be swallowed: it bumps `generation` past
    /// `pre_scan`, leaving `loaded_generation != generation`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the initial site load fails.
    pub(crate) fn reload_if_needed(&self) -> Result<Arc<SiteState>, StorageError> {
        // Fast path: the installed snapshot already satisfies the latest
        // generation. The two loads are not atomic together, but that only ever
        // produces a benign spurious slow-path entry: a false *fresh* verdict is
        // impossible because `loaded_generation` is only ever stamped to a
        // `generation` value observed before a scan, so equality means the
        // snapshot genuinely satisfies that generation.
        if self.loaded_generation.load(Ordering::Acquire) == self.generation.load(Ordering::Acquire)
        {
            return Ok(self.snapshot());
        }
        self.reload_serialized()
    }

    /// Slow path of [`reload_if_needed`](Self::reload_if_needed).
    fn reload_serialized(&self) -> Result<Arc<SiteState>, StorageError> {
        let _guard = self.reload_lock.lock();

        // Capture the generation this reload will satisfy, then double-check:
        // another caller may have reloaded while we waited for the lock.
        let pre_scan = self.generation.load(Ordering::Acquire);
        if self.loaded_generation.load(Ordering::Acquire) == pre_scan {
            return Ok(self.snapshot());
        }

        let state = if self.loaded_generation.load(Ordering::Acquire) == u64::MAX {
            self.load_from_storage()?
        } else {
            match self.load_from_storage() {
                Ok(state) => state,
                Err(e) => {
                    tracing::warn!(error = %error_chain(&e), "Failed to reload site from storage, keeping stale data");
                    // Re-stamp the stale snapshot so subsequent reads ride
                    // the fast path. If an invalidate raced this failing
                    // scan, `generation` already moved past `pre_scan`, so
                    // `loaded_generation != generation` and the next reader
                    // retries instead of swallowing the signal.
                    self.loaded_generation.store(pre_scan, Ordering::Release);
                    return Ok(self.snapshot());
                }
            }
        };

        let snapshot = Arc::new(state);
        if self.log_warnings {
            let old = self.snapshot();
            for warning in snapshot.warnings() {
                if !old.warnings().contains(warning) {
                    tracing::warn!("{warning}");
                }
            }
        }

        *self.current_snapshot.write() = Arc::clone(&snapshot);
        // Stamp the generation this snapshot satisfies. If an invalidate raced
        // the scan, `generation > pre_scan` already, so `loaded_generation !=
        // generation` and the next reader re-scans — the invalidate is never
        // lost. The snapshot itself is published by the `current_snapshot`
        // RwLock above; this Release store only governs the freshness verdict,
        // pairing with the fast-path Acquire load of `loaded_generation`.
        self.loaded_generation.store(pre_scan, Ordering::Release);

        Ok(snapshot)
    }

    /// Reloads the site, optionally checking for changes first.
    ///
    /// - `reload(true)` — unconditional reload. Always returns `Ok(true)`.
    /// - `reload(false)` — checks [`Storage::has_changed()`] first.
    ///   Returns `Ok(false)` if the backend reports no changes.
    ///   Returns `Ok(true)` if a reload was attempted.
    ///
    /// `Ok(true)` means "reload was attempted," not "new content was loaded."
    /// If the storage scan fails after `has_changed()` returns `true`, the site
    /// keeps stale data after a successful initial load.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if `has_changed()` fails (e.g., S3 connectivity)
    /// or if this is the first load and storage is unreachable.
    pub fn reload(&self, force: bool) -> Result<bool, StorageError> {
        if !force && !self.storage.has_changed()? {
            return Ok(false);
        }
        self.invalidate();
        self.reload_if_needed()?;
        Ok(true)
    }

    /// Marks the cached site structure as stale.
    ///
    /// The next call to any read method ([`navigation`](Self::navigation),
    /// [`render`](Self::render), etc.) will re-scan storage before returning.
    /// Readers that already hold a snapshot are unaffected — they continue
    /// using the previous data. This method is lock-free.
    pub fn invalidate(&self) {
        // Monotonically bump the requested generation. Validity is derived from
        // `loaded_generation == generation`, and a reload can only stamp
        // `loaded_generation` to the generation it observed before scanning, so
        // this increment can never be lost — even if it races an in-flight scan.
        self.generation.fetch_add(1, Ordering::Release);
        // A failed rescan keeps the old snapshot.
        self.invalidate_links();
    }

    /// Marks which files pages link to as stale, as a page edit that leaves
    /// the [snapshot](Self::invalidate) alone must.
    pub fn invalidate_links(&self) {
        self.link_edits.fetch_add(1, Ordering::Release);
    }

    /// Renders a page to HTML by its URL path.
    ///
    /// Looks up the page in the site structure, computes breadcrumbs, and
    /// runs the markdown rendering pipeline (or returns a cached result if
    /// the source file has not changed).
    ///
    /// `path` is a URL path without leading slash (e.g., `"guide"`,
    /// `"domain/billing"`, `""` for root).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::PageNotFound`] if no page with this path
    /// exists in the site structure.
    /// Returns [`RenderError::FileNotFound`] if the page exists but its
    /// markdown source is missing from storage.
    /// Returns [`RenderError::Storage`] if the storage backend itself fails.
    pub fn render(&self, path: &str) -> Result<PageRenderResult, RenderError> {
        let snapshot = self.reload_if_needed().map_err(RenderError::Storage)?;
        let page = snapshot
            .get_page(path)
            .ok_or_else(|| RenderError::PageNotFound(path.to_owned()))?;
        let breadcrumbs = snapshot.get_breadcrumbs(path);
        self.renderer.render(page, breadcrumbs, &snapshot)
    }

    /// Whether a page render in this process probed any of `changed`, or a
    /// file under one of them, found or not.
    #[must_use]
    pub fn has_read_file_under(&self, changed: &[PathBuf]) -> bool {
        self.renderer.has_read_file_under(changed)
    }

    /// Whether a page render in this process depended on the project file
    /// `path`, found or not: listed it in [`PageRenderResult::files`]
    /// (ignoring ASCII case), or probed it.
    #[must_use]
    pub fn has_used_file(&self, path: &str) -> bool {
        self.renderer.has_used_file(path)
    }

    /// Whether a page render in this process depended on a file under `dir`,
    /// found or not: listed one in [`PageRenderResult::files`] (ignoring ASCII
    /// case), or probed `dir` or a file under it.
    #[must_use]
    pub fn has_used_file_under(&self, dir: &Path) -> bool {
        self.renderer.has_used_file_under(dir)
    }

    /// Render a page as plain text for search indexing.
    ///
    /// Returns `None` for virtual pages (directories without content).
    /// Does not cache results or make network calls (no Kroki, no syntax highlighting).
    ///
    /// # Errors
    ///
    /// Same error conditions as [`render()`](Self::render).
    pub fn render_search_document(
        &self,
        path: &str,
    ) -> Result<Option<SearchDocument>, RenderError> {
        let snapshot = self.reload_if_needed().map_err(RenderError::Storage)?;
        let page = snapshot
            .get_page(path)
            .ok_or_else(|| RenderError::PageNotFound(path.to_owned()))?;
        self.renderer.render_search_document(page, &snapshot)
    }

    /// Returns a page's markdown source, exactly as authored.
    ///
    /// Nothing is rendered, transformed or cached: this is a single storage
    /// read.
    ///
    /// Returns `None` for virtual pages (directories without content).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::PageNotFound`] if no page with this path exists in
    /// the site structure, [`RenderError::FileNotFound`] if the page exists but
    /// its markdown source is missing from storage, and
    /// [`RenderError::Storage`] if the storage backend itself fails.
    pub fn page_markdown(&self, path: &str) -> Result<Option<String>, RenderError> {
        let snapshot = self.reload_if_needed().map_err(RenderError::Storage)?;
        let page = snapshot
            .get_page(path)
            .ok_or_else(|| RenderError::PageNotFound(path.to_owned()))?;

        if !page.has_content {
            return Ok(None);
        }

        Ok(Some(self.storage.read(path)?.text))
    }

    /// Reads a project file a page's image names, such as
    /// `docs/img/flow.png` from [`PageRenderResult::files`], or a
    /// [download](download_content_type) a page links to; see
    /// [`Storage::read_file`].
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] with
    /// [`NotFound`](rw_storage::StorageErrorKind::NotFound) if the file is
    /// missing or refused, or the error of a failed initial load.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, StorageError> {
        // S3 learns which files exist from its scan.
        let snapshot = self.reload_if_needed()?;
        if download_content_type(path).is_some()
            && !self.storage.serves_referenced_files_only()
            && !self.links_to(&snapshot, path)
        {
            return Err(StorageError::not_found(path));
        }
        self.storage.read_file(path)
    }

    /// Whether a page of `snapshot` links to the download `path`, reading
    /// every page once per snapshot and page edit.
    fn links_to(&self, snapshot: &Arc<SiteState>, path: &str) -> bool {
        let link_edits = self.link_edits.load(Ordering::Acquire);
        let mut cached = self.linked_files.lock();
        if let Some(linked) = &*cached
            && Arc::ptr_eq(&linked.snapshot, snapshot)
            && linked.link_edits == link_edits
        {
            return linked.files.contains(path);
        }
        let mut files = HashSet::new();
        for page in snapshot.pages() {
            // A page that can't be read links to nothing.
            if let (true, Some(source)) = (page.has_content, &page.source)
                && let Ok(PageText { text, includes }) = self.storage.read(&page.path)
            {
                linked_downloads(&text, source, &mut files);
                let page_includes = PageIncludes {
                    storage: Arc::clone(&self.storage),
                    published: includes,
                };
                for (path, text) in included_files(page_includes, &text, source) {
                    linked_downloads(&text, &path, &mut files);
                }
            }
        }
        let linked = files.contains(path);
        *cached = Some(LinkedFiles {
            snapshot: Arc::clone(snapshot),
            link_edits,
            files,
        });
        linked
    }

    /// Load site state from storage and build hierarchy.
    ///
    /// Uses `storage.scan()` to get documents (including virtual pages), then builds
    /// hierarchy based on path conventions. Virtual pages are identified by
    /// `has_content=false` flag. Storage resolves each document's metadata before
    /// this method builds the hierarchy.
    fn load_from_storage(&self) -> Result<SiteState, StorageError> {
        let mut builder = SiteStateBuilder::default();
        let (mut documents, warnings) = self.storage.scan()?;
        builder.add_scan_warnings(warnings);
        builder.set_source_dir_in_project(self.storage.source_dir_in_project());

        // The builder needs parents first.
        documents.sort_by_key(|d| url_depth(&d.path));

        for document in documents {
            builder.add_document(document);
        }

        Ok(builder.build())
    }
}

#[cfg(test)]
mod tests {
    // Ensure Site is Send + Sync for use with Arc
    static_assertions::assert_impl_all!(super::Site: Send, Sync);

    use std::sync::Arc;

    use rw_plantuml::prepare_diagram_source;
    use rw_storage::{Document, MockStorage, StorageErrorKind};

    use super::*;
    use crate::api::PageMeta;
    use crate::page::RenderError;
    use crate::site_state::NavItem;
    use crate::test_support::{doc, snapshot};
    use std::assert_matches;

    fn create_site_with_storage(storage: MockStorage) -> Site {
        let config = PageRendererConfig::default();
        Site::new(Arc::new(storage), Arc::new(rw_cache::NullCache), config)
    }

    #[test]
    fn mock_child_keeps_declared_namespace_none_but_effective_section_inherits() {
        let storage = MockStorage::new()
            .with_document_meta(
                "billing",
                "title: Billing\nkind: domain\nnamespace: payments",
            )
            .with_document_meta("billing/api", "title: API\nkind: system");
        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();
        let child = snapshot.get_page("billing/api").unwrap();
        assert_eq!(child.meta.namespace, None);
        assert_eq!(
            site.section_location("billing/api").unwrap().0,
            "system:payments/api"
        );
    }

    // ========================================================================
    // SiteState as SiteModel
    //
    // The only production implementation of the `rw-diagrams` port, and the
    // path a diagram `!include` takes to reach page metadata.
    // ========================================================================

    /// A content page that registers a section of `kind`.
    fn section(path: &str, title: &str, kind: &str) -> Document {
        doc(path, &format!("title: {title}\nkind: {kind}"), true)
    }

    fn named_wire_snapshot() -> SiteState {
        // This is the flattened Document boundary loaded by S3 readers, without
        // introducing an S3 transport dependency or publisher-side SiteModel.
        let documents: Vec<Document> = serde_json::from_value(serde_json::json!([
            {"path":"", "title":"Homepage", "has_content":true, "page_kind":"system", "name":"home-api"},
            {"path":"systems/payments-guide", "title":"Payments documentation", "has_content":true, "page_kind":"system", "name":"payments-api", "namespace":"commerce"},
            {"path":"services/worker-guide", "title":"Worker documentation", "has_content":true, "page_kind":"service", "name":"payments-api"}
        ])).unwrap();
        snapshot(&documents)
    }

    #[test]
    fn declared_name_drives_exact_entity_lookup_and_labels() {
        let snapshot = named_wire_snapshot();
        assert_eq!(
            snapshot.entity("system", "payments-api"),
            Some(Entity {
                title: "Payments documentation".to_owned(),
                description: None,
                url_path: Some("/systems/payments-guide".to_owned()),
            })
        );
        assert_eq!(
            snapshot.entity("service", "payments-api").unwrap().title,
            "payments-api"
        );
        assert_eq!(
            snapshot
                .entity("system", "home-api")
                .unwrap()
                .url_path
                .as_deref(),
            Some("/")
        );
        assert_eq!(snapshot.entity("system", "payments-guide"), None);
        assert_eq!(snapshot.entity("system", "Payments-api"), None);
        assert_eq!(snapshot.entity("domain", "payments-api"), None);
        assert_eq!(snapshot.entity("system", "payments_api"), None);
    }

    #[test]
    fn declared_wire_names_resolve_direct_external_and_homepage_includes() {
        let snapshot = named_wire_snapshot();
        let prepared = prepare_diagram_source(
            "@startuml\n!include systems/sys_payments_api.iuml\n!include systems/ext/sys_payments_api.iuml\n!include systems/svc_payments_api.iuml\n!include systems/sys_home_api.iuml\n@enduml",
            &[],
            None,
            Some(&snapshot),
        );
        assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
        for expected in [
            r#"System(sys_payments_api, "Payments documentation", $link="/systems/payments-guide")"#,
            r#"System_Ext(sys_payments_api, "Payments documentation", $link="/systems/payments-guide")"#,
            r#"System(svc_payments_api, "payments-api", $tags="service", $link="/services/worker-guide")"#,
            r#"System(sys_home_api, "Homepage", $link="/")"#,
        ] {
            assert!(prepared.source.contains(expected), "{}", prepared.source);
        }
        let old = prepare_diagram_source(
            "!include systems/sys_payments_guide.iuml",
            &[],
            None,
            Some(&snapshot),
        );
        assert!(!old.source.contains("Payments documentation"));
        assert_eq!(old.warnings.len(), 1);
    }

    #[test]
    fn homepage_diagram_lookup_requires_both_declarations() {
        for yaml in ["", "kind: system", "name: home-api"] {
            let snapshot = snapshot(&[doc("", yaml, true)]);
            for kind in ["system", "section"] {
                assert_eq!(snapshot.entity(kind, "root"), None);
                assert_eq!(snapshot.entity(kind, "home-api"), None);
            }
        }
    }

    fn site_with_stable_source(cache: &Arc<dyn rw_cache::Cache>, path: &str, yaml: &str) -> Site {
        // Fixed source and mtimes isolate resolution changes from own-page invalidation.
        let storage = MockStorage::new()
            .with_scanned_document(doc(path, yaml, true))
            .with_content(path, "# Target")
            .with_file(
                "dependent",
                "Dependent",
                "# Dependent\n\n[Target](/guide)\n",
            )
            .with_mtime(path, 1000.0)
            .with_mtime("dependent", 1000.0);
        Site::new(
            Arc::new(storage),
            Arc::clone(cache),
            PageRendererConfig::default(),
        )
    }

    #[test]
    fn declared_name_invalidates_fresh_site_file_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(temp.path().join("cache"), "1.0.0"));
        let old = site_with_stable_source(&cache, "guide", "kind: system\ntitle: Target");
        let first = old.render("dependent").unwrap();
        assert!(
            first.html.contains("system:default/guide"),
            "{}",
            first.html
        );
        assert!(old.render("dependent").unwrap().from_cache);
        let new = site_with_stable_source(
            &cache,
            "guide",
            "kind: system\nname: payments-api\ntitle: Target",
        );
        let updated = new.render("dependent").unwrap();
        assert!(!updated.from_cache);
        assert!(
            updated.html.contains("system:default/payments-api"),
            "{}",
            updated.html
        );
        assert!(!updated.html.contains("system:default/guide"));
        assert!(new.render("dependent").unwrap().from_cache);
    }

    #[test]
    fn declared_root_eligibility_invalidates_fresh_site_file_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(temp.path().join("cache"), "1.0.0"));
        let unnamed = site_with_stable_source(&cache, "", "kind: system\ntitle: Target");
        assert!(!unnamed.render("dependent").unwrap().from_cache);
        assert!(unnamed.render("dependent").unwrap().from_cache);
        let named = site_with_stable_source(&cache, "", "kind: system\nname: root\ntitle: Target");
        assert!(!named.render("dependent").unwrap().from_cache);
        assert!(named.render("dependent").unwrap().from_cache);
        assert_eq!(
            unnamed.snapshot().sections().get("").unwrap(),
            named.snapshot().sections().get("").unwrap()
        );
        let removed = site_with_stable_source(&cache, "", "kind: system\ntitle: Target");
        assert!(!removed.render("dependent").unwrap().from_cache);
        assert!(removed.render("dependent").unwrap().from_cache);
    }

    /// The kind filter is the whole reason the lookup takes a kind: two
    /// sections may share a name. Without it, whichever was indexed first wins
    /// and a diagram renders the wrong entity.
    #[test]
    fn entity_lookup_discriminates_two_sections_sharing_a_name() {
        let snapshot = snapshot(&[
            section("domains/billing", "Billing Domain", "domain"),
            section("domains/other/systems/billing", "Billing System", "system"),
        ]);

        assert_eq!(
            snapshot.entity("domain", "billing").map(|e| e.title),
            Some("Billing Domain".to_owned()),
        );
        assert_eq!(
            snapshot.entity("system", "billing").map(|e| e.title),
            Some("Billing System".to_owned()),
        );
    }

    #[test]
    fn entity_lookup_misses_when_no_section_has_that_kind() {
        let snapshot = snapshot(&[section("domains/billing", "Billing", "domain")]);
        assert_eq!(snapshot.entity("system", "billing"), None);
        assert_eq!(snapshot.entity("domain", "nonexistent"), None);
    }

    /// A service is titled by its own name, not by its page title — the one
    /// kind that ignores the page.
    #[test]
    fn service_is_titled_by_name_while_other_kinds_use_the_page_title() {
        let snapshot = snapshot(&[
            section(
                "domains/b/systems/i/services/invoice-api",
                "Invoice API Page Title",
                "service",
            ),
            section("domains/b", "Billing Page Title", "domain"),
        ]);

        assert_eq!(
            snapshot.entity("service", "invoice-api").map(|e| e.title),
            Some("invoice-api".to_owned()),
            "a service takes its own name",
        );
        assert_eq!(
            snapshot.entity("domain", "b").map(|e| e.title),
            Some("Billing Page Title".to_owned()),
            "every other kind takes its page title",
        );
    }

    /// `url_path` is what becomes a diagram's `$link`. A section with no
    /// content of its own has nothing to link to, so it must stay `None`
    /// rather than pointing at a page that would 404.
    #[test]
    fn url_path_is_present_only_for_sections_with_content() {
        let snapshot = snapshot(&[
            doc(
                "domains/real",
                "title: Real\nkind: domain\ndescription: Has content",
                true,
            ),
            doc("domains/virtual", "title: Virtual\nkind: domain", false),
        ]);

        let real = snapshot.entity("domain", "real").expect("real resolves");
        assert_eq!(real.url_path.as_deref(), Some("/domains/real"));
        assert_eq!(real.description.as_deref(), Some("Has content"));

        let virt = snapshot
            .entity("domain", "virtual")
            .expect("virtual still resolves");
        assert_eq!(virt.url_path, None, "no content means nothing to link to");
    }

    #[test]
    fn url_path_is_encoded_like_a_page_href() {
        for (folder, url_path) in [
            ("c#", "/systems/c%23"),
            ("100%", "/systems/100%25"),
            ("a?b", "/systems/a%3Fb"),
            ("my dir", "/systems/my%20dir"),
            ("a{b}", "/systems/a%7Bb%7D"),
            ("a\\b", "/systems/a%5Cb"),
        ] {
            let snapshot = snapshot(&[doc(
                &format!("systems/{folder}"),
                "title: Target\nkind: system\nname: target",
                true,
            )]);
            assert_eq!(
                snapshot
                    .entity("system", "target")
                    .unwrap()
                    .url_path
                    .as_deref(),
                Some(url_path),
                "{folder}"
            );
        }
    }

    /// The lookup takes section names in the site's own hyphenated spelling.
    /// Translating `PlantUML`'s underscore filenames is the caller's job, so a
    /// name arriving with underscores must simply miss.
    #[test]
    fn entity_lookup_does_not_translate_underscores() {
        let snapshot = snapshot(&[section(
            "domains/b/systems/payment-gateway",
            "Payment Gateway",
            "system",
        )]);

        assert_eq!(
            snapshot
                .entity("system", "payment-gateway")
                .map(|e| e.title),
            Some("Payment Gateway".to_owned()),
        );
        assert_eq!(snapshot.entity("system", "payment_gateway"), None);
    }

    // ========================================================================
    // Site structure tests
    // ========================================================================

    #[test]
    fn load_from_storage_sorts_children_after_parents() {
        fn outline(items: &[NavItem], depth: usize, out: &mut Vec<String>) {
            for item in items {
                out.push(format!("{}{}", "  ".repeat(depth), item.path));
                outline(&item.children, depth + 1, out);
            }
        }

        let storage = MockStorage::new()
            .with_document("level1/level2/page", "Deep Page")
            .with_document("level1/b", "B")
            .with_document("level1/level2", "Level 2")
            .with_document("level1/a", "A")
            .with_document("level1", "Level 1")
            .with_document("", "Home");
        let site = create_site_with_storage(storage);

        let mut lines = Vec::new();
        outline(&site.navigation(None).unwrap().items, 0, &mut lines);
        assert_eq!(
            lines,
            [
                "/level1",
                "  /level1/a",
                "  /level1/b",
                "  /level1/level2",
                "    /level1/level2/page",
            ]
        );
    }

    #[test]
    fn test_reload_if_needed_root_index_adds_home_page() {
        let storage =
            MockStorage::new().with_file("", "Welcome", "# Welcome\n\nHome page content.");

        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        let page = snapshot.get_page("");
        assert!(page.is_some());
        let page = page.unwrap();
        assert_eq!(page.meta.title, "Welcome");
        assert_eq!(page.path, "");
        assert!(page.has_content);
    }

    #[test]
    fn test_reload_if_needed_cyrillic_path() {
        let storage = MockStorage::new().with_document("руководство", "Руководство");

        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        let page = snapshot.get_page("руководство");
        assert!(page.is_some());
        let page = page.unwrap();
        assert_eq!(page.meta.title, "Руководство");
        assert_eq!(page.path, "руководство");
        assert!(page.has_content);
    }

    #[test]
    fn test_reload_if_needed_caches_result() {
        let storage = MockStorage::new().with_document("guide", "Guide");

        let site = create_site_with_storage(storage);

        let state1 = site.reload_if_needed().unwrap();
        let state2 = site.reload_if_needed().unwrap();

        // Should return the same Arc (cached)
        assert!(Arc::ptr_eq(&state1, &state2));
    }

    #[test]
    fn test_invalidate_clears_cached_state() {
        let storage = MockStorage::new().with_document("guide", "Guide");

        let site = create_site_with_storage(storage);

        // First reload
        let snapshot1 = site.reload_if_needed().unwrap();
        assert!(snapshot1.get_page("guide").is_some());

        // Invalidate cache
        site.invalidate();

        // Second reload - should be a different Arc
        let snapshot2 = site.reload_if_needed().unwrap();
        assert!(!Arc::ptr_eq(&snapshot1, &snapshot2));
    }

    #[test]
    fn reload_logs_a_pages_warning_once_and_keeps_reporting_it() {
        use crate::test_support::capture_warnings;

        let storage = MockStorage::new()
            .with_document_meta("", "pages: [missing]")
            .with_document("guide", "Guide");
        let site = create_site_with_storage(storage).with_warning_logs();

        let ((), logs) = capture_warnings(|| {
            site.reload(true).unwrap();
            site.reload(true).unwrap();
        });

        assert_eq!(logs.matches("missing").count(), 1, "{logs}");
        assert_eq!(
            site.warnings().unwrap(),
            ["/: slug `missing` in `pages` has no matching child, skipping"]
        );
    }

    #[test]
    fn reload_serialized_skips_scan_when_another_caller_already_reloaded() {
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );
        let loaded = site.reload_if_needed().unwrap();

        // A caller that missed the fast path and then won the lock after
        // another caller finished reloading.
        let snapshot = site.reload_serialized().unwrap();

        assert!(Arc::ptr_eq(&loaded, &snapshot));
        assert_eq!(storage.scan_count(), 1);
    }

    #[test]
    fn read_file_loads_the_site_first_and_reloads_after_invalidate() {
        let storage = Arc::new(MockStorage::new().with_project_file("docs/a.png", "png"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        assert_eq!(site.read_file("docs/a.png").unwrap(), b"png");
        assert_eq!(storage.scan_count(), 1);
        site.read_file("docs/a.png").unwrap();
        assert_eq!(storage.scan_count(), 1);
        site.invalidate();
        site.read_file("docs/a.png").unwrap();
        assert_eq!(storage.scan_count(), 2);
    }

    #[test]
    fn test_concurrent_access() {
        use std::thread;

        let storage = MockStorage::new().with_document("guide", "Guide");

        let site = Arc::new(create_site_with_storage(storage));

        // Spawn multiple threads accessing concurrently
        let handles: Vec<_> = (0..10)
            .map(|_| {
                let site = Arc::clone(&site);
                thread::spawn(move || {
                    let snapshot = site.reload_if_needed().unwrap();
                    assert!(snapshot.get_page("guide").is_some());
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_concurrent_invalidate_and_reload() {
        use std::thread;

        let storage = MockStorage::new().with_document("guide", "Guide");

        let site = Arc::new(create_site_with_storage(storage));

        // Initial load
        let _ = site.reload_if_needed().unwrap();

        // Spawn threads that invalidate and reload concurrently
        let handles: Vec<_> = (0..10)
            .map(|i| {
                let site = Arc::clone(&site);
                thread::spawn(move || {
                    if i % 2 == 0 {
                        site.invalidate();
                    } else {
                        let snapshot = site.reload_if_needed().unwrap();
                        // Site should always be valid
                        assert!(snapshot.get_page("guide").is_some());
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        // Final state should be valid
        let snapshot = site.reload_if_needed().unwrap();
        assert!(snapshot.get_page("guide").is_some());
    }

    // ========================================================================
    // Rendering tests
    // ========================================================================

    #[test]
    fn test_render_simple_markdown() {
        let storage = MockStorage::new()
            .with_file("test", "Hello", "# Hello\n\nWorld")
            .with_mtime("test", 1000.0);

        let config = PageRendererConfig::default();
        let site = Site::new(Arc::new(storage), Arc::new(rw_cache::NullCache), config);

        let result = site.render("test").unwrap();
        assert!(result.html.contains("<p>World</p>"));
        assert_eq!(result.meta.title, "Hello");
        assert!(!result.from_cache);
        assert!(result.has_content);
    }

    #[test]
    fn test_render_page_not_found() {
        let storage = MockStorage::new().with_document("exists", "Exists");

        let site = create_site_with_storage(storage);

        let result = site.render("nonexistent");
        assert_matches!(result, Err(RenderError::PageNotFound(_)));
    }

    #[test]
    fn test_render_with_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");

        let storage = MockStorage::new()
            .with_file("test", "Cached", "# Cached\n\nContent")
            .with_mtime("test", 1000.0);

        let cache: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(cache_dir, "1.0.0"));
        let config = PageRendererConfig::default();
        let site = Site::new(Arc::new(storage), cache, config);

        let result1 = site.render("test").unwrap();
        assert!(!result1.from_cache);
        assert_eq!(result1.meta.title, "Cached");

        let result2 = site.render("test").unwrap();
        assert!(result2.from_cache);
        assert_eq!(result2.meta.title, "Cached");
        assert_eq!(result1.html, result2.html);
    }

    #[test]
    fn test_render_includes_breadcrumbs() {
        let storage = MockStorage::new()
            .with_file("", "Home", "# Home")
            .with_file("domain", "Domain", "# Domain")
            .with_file("domain/page", "Page", "# Page")
            .with_mtime("domain/page", 1000.0);

        let site = create_site_with_storage(storage);

        let result = site.render("domain/page").unwrap();

        assert_eq!(result.breadcrumbs.len(), 2);
        assert_eq!(result.breadcrumbs[0].title, "Home");
        assert_eq!(result.breadcrumbs[0].path, "/");
        assert_eq!(result.breadcrumbs[1].title, "Domain");
        assert_eq!(result.breadcrumbs[1].path, "/domain");
    }

    #[test]
    fn test_render_toc_generation() {
        let storage = MockStorage::new()
            .with_file("test", "Title", "# Title\n\n## Section 1\n\n## Section 2")
            .with_mtime("test", 1000.0);

        let site = create_site_with_storage(storage);

        let result = site.render("test").unwrap();
        assert_eq!(result.toc.len(), 2);
        assert_eq!(result.toc[0].title, "Section 1");
        assert_eq!(result.toc[0].level, 2);
        assert_eq!(result.toc[1].title, "Section 2");
    }

    // ========================================================================
    // Virtual page tests
    // ========================================================================

    #[test]
    fn test_virtual_page_discovered_from_storage() {
        let storage =
            MockStorage::new().with_virtual_page("my-domain", "title: My Domain\nkind: domain");

        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        let page = snapshot.get_page("my-domain");
        assert!(page.is_some());
        let page = page.unwrap();
        assert_eq!(page.meta.title, "My Domain");
        assert!(!page.has_content); // Virtual page

        // page_kind is tracked via sections index
        let sections = snapshot.find_sections_by_name("my-domain");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].1.kind, "domain");
    }

    #[test]
    fn test_real_page_with_kind() {
        let storage =
            MockStorage::new().with_document_meta("real-domain", "title: Meta Title\nkind: domain");

        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        let page = snapshot.get_page("real-domain");
        assert!(page.is_some());
        let page = page.unwrap();
        // Should have content
        assert!(page.has_content);
        // Title from storage
        assert_eq!(page.meta.title, "Meta Title");
    }

    #[test]
    fn render_response_meta_for_page_in_section() {
        let storage = MockStorage::new()
            .with_document_meta("billing", "title: Billing\nkind: domain")
            .with_file("billing/api", "API", "# API")
            .with_mtime("billing/api", 1000.0);
        let site = create_site_with_storage(storage);
        let result = site.render("billing/api").unwrap();

        assert_eq!(
            result.response_meta,
            PageMeta {
                title: "API".to_owned(),
                path: "/billing/api".to_owned(),
                source_file: "billing/api".to_owned(),
                last_modified: "1970-01-01T00:16:40+00:00".to_owned(),
                description: None,
                kind: None,
                section_ref: "domain:default/billing".to_owned(),
                subpath: "api".to_owned(),
                document_id: "domain:default/billing#api".to_owned(),
            }
        );
    }

    #[test]
    fn render_response_meta_leaves_source_file_empty_for_virtual_page_and_homepage() {
        let storage = MockStorage::new()
            .with_file("", "Home", "# Home")
            .with_mtime("", 1000.0)
            .with_virtual_page("my-domain", "title: My Domain\nkind: domain")
            .with_mtime("my-domain", 1000.0)
            .with_document("my-domain/child", "Child");
        let site = create_site_with_storage(storage);

        for (path, has_content) in [("", true), ("my-domain", false)] {
            let result = site.render(path).unwrap();
            assert_eq!(result.has_content, has_content, "{path:?}");
            assert_eq!(result.response_meta.source_file, "", "{path:?}");
        }
    }

    #[test]
    fn test_virtual_page_renders_title_only() {
        let storage = MockStorage::new()
            .with_virtual_page("my-domain", "title: My Domain\nkind: domain")
            .with_mtime("my-domain", 1000.0)
            .with_document("my-domain/child1", "Child One")
            .with_document("my-domain/child2", "Child Two");

        let site = create_site_with_storage(storage);

        let result = site.render("my-domain").unwrap();

        assert_eq!(result.html, "<h1>My Domain</h1>\n");
        assert_eq!(result.meta.title, "My Domain");
        assert!(!result.has_content);
        assert_eq!(result.toc, [] as [rw_renderer::TocEntry; 0]);
    }

    #[test]
    fn test_virtual_page_in_navigation() {
        let storage = MockStorage::new()
            .with_virtual_page("my-domain", "title: My Domain\nkind: domain")
            .with_document("my-domain/child", "Child Page");

        let site = create_site_with_storage(storage);

        let nav = site.navigation(None).unwrap();

        assert_eq!(nav.items.len(), 1);
        assert_eq!(nav.items[0].title, "My Domain");
        assert_eq!(nav.items[0].path, "/my-domain");
        // Section is a leaf in root scope (scoped navigation)
        assert_eq!(nav.items[0].children, [] as [NavItem; 0]);
    }

    #[test]
    fn test_nested_virtual_pages() {
        let storage = MockStorage::new()
            .with_file("", "Home", "# Home")
            // Parent virtual page
            .with_virtual_page("domains", "title: Domains\nkind: section")
            // Nested virtual page
            .with_virtual_page("domains/billing", "title: Billing\nkind: domain")
            // Real page in nested virtual
            .with_document("domains/billing/overview", "Overview");

        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        // Check parent virtual
        let domains = snapshot.get_page("domains");
        assert!(domains.is_some());
        assert!(!domains.unwrap().has_content);

        // Check child virtual
        let billing = snapshot.get_page("domains/billing");
        assert!(billing.is_some());
        assert!(!billing.unwrap().has_content);

        // Check real page has correct parent
        let overview = snapshot.get_page("domains/billing/overview");
        assert!(overview.is_some());
        assert!(overview.unwrap().has_content);

        // Check navigation structure via scoped navigation
        // Domains section in root scope
        let root_nav = site.navigation(None).unwrap();
        assert_eq!(root_nav.items.len(), 1);
        assert_eq!(root_nav.items[0].title, "Domains");
        // Sections are leaves in root scope
        assert_eq!(root_nav.items[0].children, [] as [NavItem; 0]);

        // Navigate into Domains section
        let domains_nav = site.navigation(Some("section:default/domains")).unwrap();
        assert_eq!(domains_nav.items.len(), 1);
        assert_eq!(domains_nav.items[0].title, "Billing");
        // Billing is also a section, so it's a leaf in domains scope
        assert_eq!(domains_nav.items[0].children, [] as [NavItem; 0]);

        // Navigate into Billing section
        let billing_nav = site.navigation(Some("domain:default/billing")).unwrap();
        assert_eq!(billing_nav.items.len(), 1);
        assert_eq!(billing_nav.items[0].title, "Overview");
    }

    // ========================================================================
    // Cache version tests
    // ========================================================================

    #[test]
    fn test_version_change_wipes_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");

        let storage = Arc::new(
            MockStorage::new()
                .with_file("test", "Test", "# Test\n\nContent")
                .with_mtime("test", 1000.0),
        ) as Arc<dyn rw_storage::Storage>;

        // First run with version 1.0.0 — render to populate cache
        let cache_v1: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(cache_dir.clone(), "1.0.0"));
        let site_v1 = Site::new(
            Arc::clone(&storage),
            cache_v1,
            PageRendererConfig::default(),
        );
        let result1 = site_v1.render("test").unwrap();
        assert!(!result1.from_cache);

        // Verify cache is populated
        let result1b = site_v1.render("test").unwrap();
        assert!(result1b.from_cache);

        // Second run with version 2.0.0 — cache should be wiped
        let cache_v2: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(cache_dir.clone(), "2.0.0"));
        let site_v2 = Site::new(
            Arc::clone(&storage),
            cache_v2,
            PageRendererConfig::default(),
        );

        // VERSION file should be updated
        assert_eq!(
            std::fs::read_to_string(cache_dir.join("VERSION")).unwrap(),
            "2.0.0"
        );

        // First render with new version should be a cache miss
        let result2 = site_v2.render("test").unwrap();
        assert!(!result2.from_cache);
    }

    // ========================================================================
    // page_meta tests
    // ========================================================================

    #[test]
    fn test_page_meta_returns_meta_for_known_page() {
        let storage = MockStorage::new().with_document("guide", "User Guide");
        let site = create_site_with_storage(storage);

        // Trigger initial load
        let _ = site.reload_if_needed().unwrap();

        assert_eq!(site.page_meta("guide").unwrap().title, "User Guide");
    }

    #[test]
    fn test_page_meta_returns_none_for_unknown_page() {
        let storage = MockStorage::new().with_document("guide", "Guide");
        let site = create_site_with_storage(storage);

        let _ = site.reload_if_needed().unwrap();

        assert!(site.page_meta("nonexistent").is_none());
    }

    // ========================================================================
    // Storage error propagation tests
    // ========================================================================

    #[test]
    fn test_reload_if_needed_scan_error_on_initial_load() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let result = site.reload_if_needed();

        assert!(result.is_err());
        assert_eq!(result.err().unwrap().kind, StorageErrorKind::Unavailable);
    }

    #[test]
    fn invalidate_rereads_links_when_the_rescan_fails() {
        let storage = Arc::new(
            MockStorage::new()
                .with_file("guide", "Guide", "# Guide\n")
                .with_project_file("guide/spec.pdf", b"pdf".as_slice()),
        );
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );
        assert!(site.read_file("guide/spec.pdf").is_err());

        storage.set_content("guide", "# Guide\n\n[spec](spec.pdf)\n");
        storage.set_scan_error(Some(StorageErrorKind::Unavailable));
        site.invalidate();

        assert_eq!(site.read_file("guide/spec.pdf").unwrap(), b"pdf");
    }

    #[test]
    fn test_reload_keeps_stale_data_on_subsequent_scan_error() {
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let config = PageRendererConfig::default();
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            config,
        );

        // Initial load succeeds
        let snapshot = site.reload_if_needed().unwrap();
        assert!(snapshot.get_page("guide").is_some());

        // Make storage fail
        storage.set_scan_error(Some(StorageErrorKind::Unavailable));
        site.invalidate();

        // Reload should succeed with stale data
        let snapshot2 = site.reload_if_needed().unwrap();
        assert!(snapshot2.get_page("guide").is_some());
    }

    #[test]
    fn test_reload_after_failure_does_not_repeat_storage_scan() {
        // After a failed reload, subsequent reads must take the fast path and
        // return stale data, NOT re-enter the slow path and re-call storage.
        // Otherwise every read during a backend outage would serialize on the
        // reload mutex and hit the unreachable backend.
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        // Initial load: one scan, succeeds
        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 1);

        // Backend goes down; explicit invalidate signals "please reload"
        storage.set_scan_error(Some(StorageErrorKind::Unavailable));
        site.invalidate();

        // First read after invalidate retries storage and falls back to stale data
        let snapshot = site.reload_if_needed().unwrap();
        assert!(snapshot.get_page("guide").is_some());
        assert_eq!(storage.scan_count(), 2);

        // Subsequent reads must NOT re-scan storage — they ride the fast path
        for _ in 0..5 {
            let snapshot = site.reload_if_needed().unwrap();
            assert!(snapshot.get_page("guide").is_some());
        }
        assert_eq!(storage.scan_count(), 2);

        // After explicit invalidate, the next read retries storage again
        site.invalidate();
        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 3);
    }

    #[test]
    fn test_reload_recovers_after_storage_comes_back() {
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 1);

        // Outage
        storage.set_scan_error(Some(StorageErrorKind::Unavailable));
        site.invalidate();
        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 2);

        // Backend comes back; invalidate to signal a retry
        storage.set_scan_error(None);
        site.invalidate();

        let snapshot = site.reload_if_needed().unwrap();
        assert!(snapshot.get_page("guide").is_some());
        // The recovery reload must actually re-call storage, not just serve
        // the stale snapshot (which would also contain "guide").
        assert_eq!(storage.scan_count(), 3);
    }

    #[test]
    fn test_navigation_propagates_storage_error_on_initial_failure() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let error = site.navigation(Some("domain:default/billing")).unwrap_err();
        let NavigationError::Storage(error) = error else {
            panic!("expected a storage error, got {error:?}");
        };
        assert_eq!(error.kind, StorageErrorKind::Unavailable);
    }

    // A caller that maps "no path" to a 404 must not see an unreachable backend
    // as a missing page: the initial snapshot holds only the implicit root, so
    // swallowing the load failure would resolve every explicit section to None.
    #[test]
    fn test_page_path_for_propagates_storage_error_on_initial_failure() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let result = site.page_path_for("domain:default/billing", "api");

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind, StorageErrorKind::Unavailable);
    }

    #[test]
    fn test_render_propagates_storage_error_on_initial_failure() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let result = site.render("test");
        assert_matches!(result, Err(RenderError::Storage(_)));
    }

    #[test]
    fn test_has_page_under_propagates_storage_error_on_initial_failure() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let result = site.has_page_under("test");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind, StorageErrorKind::Unavailable);
    }

    #[test]
    fn test_panic_under_reload_lock_does_not_brick_subsequent_reads() {
        // A transient panic inside `storage.scan()` (called while
        // `reload_lock` is held) must not brick `rw serve`: a poisoning
        // `std::sync::Mutex` would make every later `lock().unwrap()` panic.
        // Pins that reads succeed after a scan panic, whatever the lock type.
        //
        // We deliberately do not install a custom panic hook to suppress
        // stderr output: `panic::set_hook` is process-global and races with
        // any other test that panics in parallel (the worst case leaks the
        // suppressing hook for the rest of the run). A single backtrace line
        // for the induced panic is the lesser evil.
        use std::panic;

        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Arc::new(Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        ));

        // Initial load succeeds.
        site.reload_if_needed().unwrap();
        assert!(site.has_page_under("guide").unwrap());

        // Force the next reload to panic while `reload_lock` is held.
        storage.set_scan_panic(true);
        site.invalidate();
        let panicked = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            site.reload_if_needed().ok();
        }));
        assert!(panicked.is_err(), "scan was expected to panic");

        // Recovery path: storage stops panicking, signal a retry.
        storage.set_scan_panic(false);
        site.invalidate();

        // Before the fix, every read panicked here because `reload_lock`
        // stayed poisoned. These calls must just work.
        assert!(site.has_page_under("guide").unwrap());
        let nav = site.navigation(None).unwrap();
        assert!(nav.items.iter().any(|i| i.path == "/guide"));
    }

    // ========================================================================
    // reload() tests
    // ========================================================================

    #[test]
    fn test_reload_false_reloads_when_has_changed_returns_true() {
        let storage = MockStorage::new().with_document("guide", "Guide");
        let site = create_site_with_storage(storage);

        // Initial load
        site.reload_if_needed().unwrap();

        // MockStorage inherits default has_changed() -> true,
        // so reload(false) should still trigger a reload.
        let result = site.reload(false).unwrap();
        assert!(result);
    }

    #[test]
    fn test_reload_true_always_reloads() {
        let storage = MockStorage::new().with_document("guide", "Guide");
        let site = create_site_with_storage(storage);

        // Initial load
        site.reload_if_needed().unwrap();

        let result = site.reload(true).unwrap();
        assert!(result);
    }

    #[test]
    fn test_reload_propagates_storage_errors_on_initial_load() {
        let storage = MockStorage::new().with_scan_error(StorageErrorKind::Unavailable);
        let site = create_site_with_storage(storage);

        let result = site.reload(true);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind, StorageErrorKind::Unavailable);
    }

    #[test]
    fn test_reload_false_skips_when_has_changed_returns_false() {
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        // Initial load
        site.reload_if_needed().unwrap();

        // Simulate no changes
        storage.set_has_changed(Some(Ok(false)));

        let result = site.reload(false).unwrap();
        assert!(!result);
    }

    #[test]
    fn test_reload_false_reloads_before_first_scan() {
        // Before any scan(), has_changed() defaults to true, so
        // reload(false) should perform the initial load.
        let storage = MockStorage::new().with_document("guide", "Guide");
        let site = create_site_with_storage(storage);

        let result = site.reload(false).unwrap();
        assert!(result);

        // Verify data was actually loaded
        assert!(site.has_page_under("guide").unwrap());
    }

    #[test]
    fn test_reload_false_propagates_has_changed_error() {
        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        // Initial load
        site.reload_if_needed().unwrap();

        // Simulate has_changed error
        storage.set_has_changed(Some(Err(StorageErrorKind::Unavailable)));

        let result = site.reload(false);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind, StorageErrorKind::Unavailable);
    }

    #[test]
    fn load_from_storage_inherits_namespace_into_child_section() {
        // Parent section declares namespace=payments; the child section declares
        // only a kind, so it must inherit the namespace from its parent.
        let storage = MockStorage::new()
            .with_document_meta(
                "billing",
                "title: Billing\nkind: domain\nnamespace: payments",
            )
            .with_document_meta("billing/payments-api", "title: API\nkind: system");
        let site = create_site_with_storage(storage);

        let snapshot = site.reload_if_needed().unwrap();

        assert_eq!(
            snapshot.section_location("billing").0,
            "domain:payments/billing"
        );
        assert_eq!(
            snapshot.section_location("billing/payments-api").0,
            "system:payments/payments-api"
        );
    }

    #[test]
    fn list_sections_returns_sections_through_site() {
        let storage = MockStorage::new()
            .with_document_meta("billing", "title: Billing\nkind: domain")
            .with_document("billing/overview", "Overview");
        let site = create_site_with_storage(storage);

        let sections = site.list_sections().expect("list_sections");

        // The explicit billing section is present...
        let billing = sections
            .iter()
            .find(|s| s.section_ref == "domain:default/billing")
            .expect("billing section");
        assert_eq!(billing.path, "billing");
        // ...and the root section is always present.
        assert!(sections.iter().any(|s| s.path.is_empty()));
    }

    #[test]
    fn list_pages_returns_pages_through_site() {
        let storage = MockStorage::new()
            .with_document_meta("billing", "title: Billing\nkind: domain")
            .with_document("billing/overview", "Overview");
        let site = create_site_with_storage(storage);

        let pages = site.list_pages().expect("list_pages");

        // The page inside the billing section keys under that section ref with a
        // section-relative subpath.
        let overview = pages
            .iter()
            .find(|p| p.title == "Overview")
            .expect("overview page");
        assert_eq!(overview.section_ref, "domain:default/billing");
        assert_eq!(overview.subpath, "overview");

        // The billing section's own root page is present, empty subpath.
        let billing = pages
            .iter()
            .find(|p| p.title == "Billing")
            .expect("billing page");
        assert_eq!(billing.section_ref, "domain:default/billing");
        assert_eq!(billing.subpath, "");
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact, non-arithmetic values set via with_mtime
    fn list_pages_carries_per_page_mtime_from_storage() {
        // billing/overview has an explicit mtime; the billing section root has none.
        let storage = MockStorage::new()
            .with_document_meta("billing", "title: Billing\nkind: domain")
            .with_document("billing/overview", "Overview")
            .with_mtime("billing/overview", 1_700_000_000.0);
        let site = create_site_with_storage(storage);

        let pages = site.list_pages().expect("list_pages");

        let overview = pages
            .iter()
            .find(|p| p.title == "Overview")
            .expect("overview page");
        assert_eq!(overview.mtime, 1_700_000_000.0);

        // A page whose storage has no recorded mtime falls back to the epoch.
        let billing = pages
            .iter()
            .find(|p| p.title == "Billing")
            .expect("billing page");
        assert_eq!(billing.mtime, 0.0);
    }

    #[test]
    fn list_pages_carries_the_site_path_render_accepts() {
        let storage = MockStorage::new()
            .with_document_meta("billing", "title: Billing\nkind: domain")
            .with_document("billing/overview", "Overview")
            .with_content("billing/overview", "# Overview")
            .with_mtime("billing/overview", 1_700_000_000.0);
        let site = create_site_with_storage(storage);

        let pages = site.list_pages().expect("list_pages");

        let overview = pages
            .iter()
            .find(|p| p.title == "Overview")
            .expect("overview page");
        // The path is the site path (not the section-relative subpath), and it is
        // the key `render` takes.
        assert_eq!(overview.path, "billing/overview");
        assert!(site.render(&overview.path).is_ok());
    }

    #[test]
    fn test_navigation_ordered_by_pages_field() {
        let storage = MockStorage::new()
            .with_document_meta("", "title: Home\npages: [getting-started, config]")
            .with_document("advanced", "Advanced Topics")
            .with_document("config", "Configuration")
            .with_document("getting-started", "Getting Started");

        let site = create_site_with_storage(storage);
        let snapshot = site.reload_if_needed().unwrap();
        let nav = snapshot.navigation("");

        assert_eq!(nav.items[0].path, "/getting-started");
        assert_eq!(nav.items[1].path, "/config");
        assert_eq!(nav.items[2].path, "/advanced"); // unlisted
    }

    #[test]
    fn navigation_orders_virtual_and_real_siblings_by_path() {
        for (root_meta, expected) in [
            ("title: Home", ["/alpha", "/beta", "/gamma"]),
            ("title: Home\npages: [gamma]", ["/gamma", "/alpha", "/beta"]),
        ] {
            let storage = MockStorage::new()
                .with_document_meta("", root_meta)
                .with_document("gamma", "Gamma")
                .with_virtual_page("beta", "title: Beta")
                .with_document("beta/child", "Child")
                .with_document("alpha", "Alpha");

            let site = create_site_with_storage(storage);
            let snapshot = site.reload_if_needed().unwrap();
            let paths: Vec<_> = snapshot
                .navigation("")
                .items
                .into_iter()
                .map(|item| item.path)
                .collect();

            assert_eq!(paths, expected, "root meta: {root_meta:?}");
        }
    }

    #[test]
    fn test_render_cache_busts_when_referenced_page_title_changes() {
        use std::fs;

        use rw_storage_fs::FsStorage;

        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        fs::create_dir_all(&docs).unwrap();

        // Page A links to section B via a wikilink; the rendered display text
        // is B's title, resolved from the live snapshot.
        fs::write(docs.join("index.md"), "# Home").unwrap();
        fs::write(docs.join("a.md"), "# A\n\nSee [[domain:b]].").unwrap();
        // B is a section (kind: domain) with an H1 title.
        fs::write(docs.join("b.md"), "---\nkind: domain\n---\n\n# Old Title").unwrap();

        // Persistent cache so the page render is actually cached between calls.
        let cache: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(dir.path().join("cache"), "1.0.0"));
        let config = PageRendererConfig::default();
        let site = Site::new(
            Arc::new(FsStorage::new(dir.path().to_path_buf(), docs.clone())),
            cache,
            config,
        );

        // First render: cache miss, display text is B's current title.
        let r1 = site.render("a").unwrap();
        assert!(!r1.from_cache);
        assert!(r1.html.contains("Old Title"), "r1 html: {}", r1.html);

        // Second render, no changes: cache hit (proves caching is active).
        let r2 = site.render("a").unwrap();
        assert!(
            r2.from_cache,
            "A should be cached on an unchanged re-render"
        );

        // Change B's title only; A's own source file is untouched.
        fs::write(docs.join("b.md"), "---\nkind: domain\n---\n\n# New Title").unwrap();
        // Trigger a reload as the file-watcher handler would.
        site.invalidate();

        // A must re-render (cache busted by the resolution fingerprint) and
        // show B's new title — not the stale cached "Old Title".
        let r3 = site.render("a").unwrap();
        assert!(!r3.from_cache, "A should re-render after B's title changed");
        assert!(r3.html.contains("New Title"), "r3 html: {}", r3.html);
        assert!(!r3.html.contains("Old Title"), "r3 html: {}", r3.html);
    }

    #[test]
    fn test_invalidate_during_successful_scan_is_not_swallowed() {
        // If an invalidate() lands *during* a successful scan, the freshly
        // built snapshot is already stale w.r.t. that signal, so the next read
        // must re-scan rather than ride the fast path.
        //
        // This is deterministic, not a threaded race: the scan_hook reenters
        // invalidate() synchronously from inside scan() (while reload_if_needed
        // is on the stack), reproducing the exact mid-scan ordering without
        // timing dependence. Keep it that way — do not convert to threads.
        use std::sync::Weak;

        let storage = Arc::new(MockStorage::new().with_document("guide", "Guide"));
        let site = Arc::new(Site::new(
            Arc::clone(&storage) as Arc<dyn rw_storage::Storage>,
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        ));

        // Initial successful load: scan #1.
        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 1);

        // Arrange: the NEXT scan fires invalidate() exactly once, mid-scan.
        // Weak avoids a Site<->storage<->hook reference cycle.
        let weak: Weak<Site> = Arc::downgrade(&site);
        let fired = std::sync::atomic::AtomicBool::new(false);
        storage.set_scan_hook(Some(Box::new(move || {
            if !fired.swap(true, Ordering::SeqCst)
                && let Some(site) = weak.upgrade()
            {
                site.invalidate();
            }
        })));

        // Trigger the reload that the hook will invalidate mid-flight: scan #2.
        site.invalidate();
        site.reload_if_needed().unwrap();
        assert_eq!(storage.scan_count(), 2);

        // Clear the hook so the next scan is a normal success.
        storage.set_scan_hook(None);

        site.reload_if_needed().unwrap();
        assert_eq!(
            storage.scan_count(),
            3,
            "invalidate() during a successful scan must force a re-scan"
        );
    }

    #[test]
    fn test_page_ordering_end_to_end_with_fs() {
        use std::fs;

        use rw_storage_fs::FsStorage;

        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        fs::create_dir_all(&docs).unwrap();

        fs::write(docs.join("index.md"), "# Home").unwrap();
        fs::write(docs.join("advanced.md"), "# Advanced").unwrap();
        fs::write(docs.join("getting-started.md"), "# Getting Started").unwrap();
        fs::write(docs.join("configuration.md"), "# Configuration").unwrap();
        fs::write(
            docs.join("meta.yaml"),
            "pages:\n  - getting-started\n  - configuration",
        )
        .unwrap();

        let storage = FsStorage::new(dir.path().to_path_buf(), docs);
        let config = PageRendererConfig::default();
        let site = Site::new(Arc::new(storage), Arc::new(rw_cache::NullCache), config);
        let snapshot = site.reload_if_needed().unwrap();
        let nav = snapshot.navigation("");

        assert_eq!(nav.items.len(), 3);
        assert_eq!(nav.items[0].path, "/getting-started");
        assert_eq!(nav.items[1].path, "/configuration");
        assert_eq!(nav.items[2].path, "/advanced"); // unlisted, alphabetical
    }

    #[test]
    fn test_leaf_page_relative_link_resolves_to_sibling() {
        use rw_storage_fs::FsStorage;

        let temp = tempfile::tempdir().unwrap();
        let docs = temp.path().join("docs");
        let specs = docs.join("specs");
        std::fs::create_dir_all(&specs).unwrap();
        // Two sibling leaf pages: docs/specs/notif.md and docs/specs/inbox.md.
        std::fs::write(specs.join("notif.md"), "# Notif\n\n[inbox](./inbox.md)").unwrap();
        std::fs::write(specs.join("inbox.md"), "# Inbox").unwrap();

        let storage = FsStorage::new(temp.path().to_path_buf(), docs);
        let config = PageRendererConfig::default();
        let site = Site::new(Arc::new(storage), Arc::new(rw_cache::NullCache), config);

        let result = site.render("specs/notif").unwrap();

        assert!(
            result.html.contains(r#"href="/specs/inbox""#),
            "leaf sibling link should resolve to /specs/inbox, got: {}",
            result.html
        );
    }

    #[test]
    fn a_file_spelled_unlike_on_disk_is_not_found_with_the_hint() {
        use rw_storage_fs::FsStorage;

        let temp = tempfile::tempdir().unwrap();
        let docs = temp.path().join("docs");
        std::fs::create_dir_all(docs.join("img")).unwrap();
        std::fs::write(docs.join("img/logo.png"), "png").unwrap();
        std::fs::write(docs.join("spec.pdf"), "pdf").unwrap();
        std::fs::write(
            docs.join("index.md"),
            "![a](img/logo.png) ![b](img/Logo.PNG) [spec](Spec.pdf)",
        )
        .unwrap();
        // Only a case-insensitive filesystem resolves the misspelled paths.
        if !docs.join("IMG/LOGO.png").exists() {
            return;
        }
        let storage = FsStorage::new(temp.path().to_path_buf(), docs);
        let site = Site::new(
            Arc::new(storage),
            Arc::new(rw_cache::NullCache),
            PageRendererConfig::default(),
        );

        let result = site.render("").unwrap();
        assert_eq!(
            result.warnings,
            [
                "linked file `docs/Spec.pdf` not found; the file on disk is `docs/spec.pdf`",
                "image `docs/img/Logo.PNG` not found; the file on disk is `docs/img/logo.png`",
            ]
        );
        assert_eq!(site.read_file("docs/img/logo.png").unwrap(), b"png");
        assert!(site.read_file("docs/img/Logo.PNG").is_err());
        assert!(site.read_file("docs/Spec.pdf").is_err());
    }

    #[test]
    fn a_misspelled_include_is_not_cached() {
        use rw_storage_fs::FsStorage;

        let temp = tempfile::tempdir().unwrap();
        let docs = temp.path().join("docs");
        std::fs::create_dir_all(docs.join("_partials")).unwrap();
        std::fs::write(docs.join("_partials/note.md"), "Note.").unwrap();
        std::fs::write(docs.join("index.md"), "::include[_Partials/note.md]").unwrap();
        // Only a case-insensitive filesystem resolves the misspelled path.
        if !docs.join("_PARTIALS/note.md").exists() {
            return;
        }
        let cache: Arc<dyn rw_cache::Cache> =
            Arc::new(rw_cache::FileCache::new(temp.path().join("cache"), "1.0.0"));
        let site = Site::new(
            Arc::new(FsStorage::new(temp.path().to_path_buf(), docs.clone())),
            cache,
            PageRendererConfig::default(),
        );

        let first = site.render("").unwrap();
        assert_eq!(
            first.warnings,
            [
                "include `docs/_Partials/note.md` not found; the file on disk is \
              `docs/_partials/note.md`"
            ]
        );
        assert!(!site.render("").unwrap().from_cache);

        // A case-only rename keeps the folder's mtime.
        std::fs::rename(docs.join("_partials"), docs.join("_Partials")).unwrap();
        let renamed = site.render("").unwrap();
        assert!(renamed.warnings.is_empty(), "{:?}", renamed.warnings);
        assert!(renamed.html.contains("Note."), "{}", renamed.html);
    }

    // ========================================================================
    // page_markdown
    // ========================================================================

    #[test]
    fn test_page_markdown_keeps_frontmatter() {
        let source = "---\ntitle: Guide\nkind: domain\n---\n\n# Guide\n\nBody.\n";
        let storage = MockStorage::new()
            .with_file("guide", "Guide", source)
            .with_mtime("guide", 1000.0);
        let site = create_site_with_storage(storage);

        let markdown = site.page_markdown("guide").unwrap();

        assert_eq!(
            markdown.as_deref(),
            Some(source),
            "frontmatter carries title/kind an agent can use"
        );
    }

    #[test]
    fn test_page_markdown_is_returned_verbatim() {
        let source = "# Guide\n\nSee [[billing::api]].\n\n```plantuml\nA -> B\n```\n";
        let storage = MockStorage::new()
            .with_file("guide", "Guide", source)
            .with_mtime("guide", 1000.0);
        let site = create_site_with_storage(storage);

        let markdown = site.page_markdown("guide").unwrap();

        assert_eq!(
            markdown.as_deref(),
            Some(source),
            "wikilinks, directives and diagram fences are left untouched"
        );
    }

    #[test]
    fn test_page_markdown_virtual_page_returns_none() {
        let storage = MockStorage::new().with_virtual_page("section", "title: Section");
        let site = create_site_with_storage(storage);

        assert_eq!(site.page_markdown("section").unwrap(), None);
    }

    #[test]
    fn test_page_markdown_unknown_path_is_page_not_found() {
        let site = create_site_with_storage(MockStorage::new());

        assert_matches!(
            site.page_markdown("missing"),
            Err(RenderError::PageNotFound(_))
        );
    }
}

#[cfg(test)]
mod ambiguity_tests {
    use rw_plantuml::prepare_diagram_source;

    use crate::test_support::{assert_candidate_order, capture_warnings, doc, snapshot};

    #[test]
    fn ambiguous_include_warns_with_a_candidate_field_filter() {
        use crate::test_support::capture_warnings_matching;

        let snapshot = snapshot(&[
            doc("a/shared", "kind: system\nnamespace: billing", true),
            doc("b/shared", "kind: system\nnamespace: shipping", true),
        ]);
        let (prepared, logs) = capture_warnings_matching(
            |meta| {
                *meta.level() == tracing::Level::WARN && meta.fields().field("candidates").is_some()
            },
            || {
                prepare_diagram_source(
                    "!include systems/sys_shared.iuml",
                    &[],
                    None,
                    Some(&snapshot),
                )
            },
        );
        assert_eq!(prepared.warnings, [] as [String; 0]);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert_candidate_order(
            &logs,
            &[
                ("system:billing/shared", "/a/shared"),
                ("system:shipping/shared", "/b/shared"),
            ],
        );
    }

    #[test]
    fn ambiguous_metadata_include_emits_one_warning() {
        let snapshot = snapshot(&[
            doc(
                "z/shared",
                "kind: system\nnamespace: billing\ntitle: Billing",
                true,
            ),
            doc(
                "a/shared",
                "kind: system\nnamespace: shipping\ntitle: Shipping",
                true,
            ),
        ]);
        let (prepared, logs) = capture_warnings(|| {
            prepare_diagram_source(
                "!include systems/sys_shared.iuml",
                &[],
                None,
                Some(&snapshot),
            )
        });
        assert_eq!(prepared.warnings, [] as [String; 0]);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains("kind=system"), "{logs}");
        assert!(logs.contains("name=shared"), "{logs}");
        assert_candidate_order(
            &logs,
            &[
                ("system:shipping/shared", "/a/shared"),
                ("system:billing/shared", "/z/shared"),
            ],
        );
        assert!(logs.contains("namespace"), "{logs}");
        assert!(logs.contains("distinct explicit names"), "{logs}");
    }

    #[test]
    fn ambiguous_lookup_picks_the_same_section_in_every_snapshot() {
        use rw_diagrams::SiteModel;

        let docs = [
            doc("z/shared", "kind: system\nnamespace: billing", true),
            doc("a/shared", "kind: system\nnamespace: shipping", true),
        ];
        for _ in 0..40 {
            let snapshot = snapshot(&docs);
            let (entity, _) = capture_warnings(|| snapshot.entity("system", "shared"));
            assert_eq!(entity.unwrap().url_path.as_deref(), Some("/a/shared"));
        }
    }

    #[test]
    fn all_c4_kinds_and_external_includes_warn_without_changing_selection() {
        use rw_diagrams::{Entity, SiteModel};

        for (kind, prefix, a_ref, z_ref, regular_label) in [
            (
                "domain",
                "dmn",
                "domain:shipping/shared",
                "domain:billing/shared",
                "$tags=\"domain\"",
            ),
            (
                "system",
                "sys",
                "system:shipping/shared",
                "system:billing/shared",
                "System(sys_shared,",
            ),
            (
                "service",
                "svc",
                "service:shipping/shared",
                "service:billing/shared",
                "$tags=\"service\"",
            ),
        ] {
            let snapshot = snapshot(&[
                doc(
                    "z/shared",
                    &format!("kind: {kind}\nnamespace: billing\ntitle: Billing"),
                    true,
                ),
                doc(
                    "a/shared",
                    &format!("kind: {kind}\nnamespace: shipping\ntitle: Shipping"),
                    true,
                ),
                doc("other/shared", "kind: component\nnamespace: other", true),
            ]);
            let original = snapshot.find_sections_by_name("shared");
            let path = "/a/shared";
            let expected = Entity {
                title: if kind == "service" {
                    "shared"
                } else {
                    "Shipping"
                }
                .to_owned(),
                description: None,
                url_path: Some(path.to_owned()),
            };
            let fingerprint = snapshot.resolution_fingerprint();
            let disabled = tracing::subscriber::with_default(
                tracing::subscriber::NoSubscriber::default(),
                || snapshot.entity(kind, "shared"),
            );
            assert_eq!(disabled, Some(expected.clone()));
            for external in [false, true] {
                let subdir = if external { "ext/" } else { "" };
                let (prepared, logs) = capture_warnings(|| {
                    prepare_diagram_source(
                        &format!("!include systems/{subdir}{prefix}_shared.iuml"),
                        &[],
                        None,
                        Some(&snapshot),
                    )
                });
                assert_eq!(prepared.warnings, [] as [String; 0]);
                assert_eq!(logs.lines().count(), 1, "{logs}");
                assert_candidate_order(&logs, &[(a_ref, "/a/shared"), (z_ref, "/z/shared")]);
                assert!(!logs.contains("component:"), "{logs}");
                assert!(
                    prepared.source.contains(if external {
                        "System_Ext("
                    } else {
                        regular_label
                    }),
                    "{}",
                    prepared.source
                );
                assert!(
                    prepared.source.contains(&format!("\"{}\"", expected.title)),
                    "{}",
                    prepared.source
                );
                assert!(
                    prepared.source.contains(&format!("$link=\"{path}\"")),
                    "{}",
                    prepared.source
                );
            }
            let (selected, _) = capture_warnings(|| snapshot.entity(kind, "shared"));
            assert_eq!(selected, Some(expected));
            assert_eq!(snapshot.find_sections_by_name("shared"), original);
            assert_eq!(snapshot.resolution_fingerprint(), fingerprint);
        }
    }

    #[test]
    fn nonambiguous_lookups_are_quiet_and_full_ref_duplicates_still_warn() {
        let (snapshot, construction) = capture_warnings(|| {
            snapshot(&[
                doc("a/shared", "kind: system\nnamespace: billing", true),
                doc("b/shared", "kind: system\nnamespace: billing", true),
                doc("c/shared", "kind: service\nnamespace: shipping", true),
                doc("unique", "kind: domain", true),
            ])
        });
        assert_eq!(construction, "");
        assert_eq!(
            snapshot.warnings(),
            [
                "/b/shared: section `system:billing/shared` is also declared by /a/shared; refs resolve to /a/shared"
            ]
        );
        for (include, resolves) in [
            ("systems/sys_shared.iuml", true),
            ("systems/svc_shared.iuml", true),
            ("systems/dmn_unique.iuml", true),
            ("systems/dmn_shared.iuml", false),
            ("systems/sys_missing.iuml", false),
        ] {
            let (prepared, logs) = capture_warnings(|| {
                prepare_diagram_source(&format!("!include {include}"), &[], None, Some(&snapshot))
            });
            assert!(logs.is_empty(), "{include}: {logs}");
            assert_eq!(prepared.warnings.is_empty(), resolves, "{include}");
        }
    }

    #[test]
    fn mixed_collisions_list_every_path_once_per_actual_lookup() {
        let (snapshot, construction) = capture_warnings(|| {
            snapshot(&[
                doc("z/shared", "kind: system\nnamespace: billing", true),
                doc(
                    "a/guide",
                    "kind: system\nnamespace: billing\nname: shared",
                    false,
                ),
                doc("m/shared", "kind: system\nnamespace: shipping", true),
            ])
        });
        assert_eq!(construction, "");
        assert_eq!(
            snapshot.warnings(),
            [
                "/z/shared: section `system:billing/shared` is also declared by /a/guide; refs resolve to /a/guide"
            ]
        );
        let (prepared, logs) = capture_warnings(|| {
            prepare_diagram_source(
                "!include systems/sys_shared.iuml\n!include systems/ext/sys_shared.iuml",
                &[],
                None,
                Some(&snapshot),
            )
        });
        assert_eq!(prepared.warnings, [] as [String; 0]);
        assert_eq!(logs.lines().count(), 2, "{logs}");
        for event in logs.lines() {
            assert_candidate_order(
                event,
                &[
                    ("system:billing/shared", "/a/guide"),
                    ("system:shipping/shared", "/m/shared"),
                    ("system:billing/shared", "/z/shared"),
                ],
            );
            assert_eq!(event.matches("system:").count(), 3, "{event}");
        }
    }

    #[test]
    fn only_explicitly_named_kind_declaring_roots_join_include_candidates() {
        for (root, name, warns) in [
            ("kind: system\nname: shared", "shared", true),
            ("kind: system", "root", false),
            ("name: shared", "shared", false),
            ("", "root", false),
        ] {
            let snapshot = snapshot(&[
                doc(
                    "",
                    &format!("namespace: home\ntitle: Homepage\n{root}"),
                    false,
                ),
                doc(
                    "guide",
                    &format!("kind: system\nnamespace: billing\nname: {name}\ntitle: Guide"),
                    false,
                ),
            ]);
            let (prepared, logs) = capture_warnings(|| {
                prepare_diagram_source(
                    &format!("!include systems/sys_{name}.iuml"),
                    &[],
                    None,
                    Some(&snapshot),
                )
            });
            assert_eq!(prepared.warnings, [] as [String; 0]);
            assert!(
                !prepared.source.contains("$link="),
                "metadata-only entities have no link"
            );
            assert_eq!(logs.lines().count(), usize::from(warns), "{root}: {logs}");
            if warns {
                assert_candidate_order(
                    &logs,
                    &[
                        ("system:home/shared", "/"),
                        ("system:billing/shared", "/guide"),
                    ],
                );
            } else {
                assert!(prepared.source.contains("\"Guide\""), "{}", prepared.source);
            }
        }
    }

    #[test]
    fn cross_namespace_short_name_collision_is_quiet_until_looked_up() {
        let (snapshot, logs) = capture_warnings(|| {
            snapshot(&[
                doc("a/shared", "kind: system\nnamespace: billing", true),
                doc("b/shared", "kind: system\nnamespace: shipping", true),
            ])
        });
        assert!(logs.is_empty(), "{logs}");
        let (prepared, logs) = capture_warnings(|| {
            prepare_diagram_source(
                "!include systems/sys_shared.iuml",
                &[],
                None,
                Some(&snapshot),
            )
        });
        assert_eq!(prepared.warnings, [] as [String; 0]);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert_candidate_order(
            &logs,
            &[
                ("system:billing/shared", "/a/shared"),
                ("system:shipping/shared", "/b/shared"),
            ],
        );
    }
}
