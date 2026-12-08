use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use craft::automation::control::{ControlChannel, ControlRequest};
use craft::host::{FileError, Files, Host, PendingPick, PickId, PickRequest, Picked, Wake, WriteIntent};
use craft::platform::appearance::SystemReader;
use craft::platform::browser_files::BrowserFiles;
use craft::platform::clipboard::{Clipboard, ClipboardError, EventClipboard, Flavor, LateOffers, TEXT};
use craft::platform::open::{FileIntake, IntakeSender};
use craft::print::spool::Spool;
use craft::settings::{LocalStorageFiles, Location, OpenOptions, SettingsStore, SharedSettings};
use craft::ui::InstallSpec;
use craft::ui::shell::embed;
use craft::window::system::NoWindows;
use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry,
    PanelSlice, ReadbackVerifiedReceipt, SliceApp, ViewportInputMap,
};
use fogbreak_craft_theme::EmbeddedChrome;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::{ClipboardEvent, HtmlCanvasElement};
use wordcraft_doc::Block;
use wordcraft_engine::Session;
use wordcraft_layout::Placed;
use wordcraft_ui_egui::prefs::Prefs;
use wordcraft_ui_egui::{Services, WordApp};

use crate::host_bridge::{
    ActionQueue, ENGINE_ID, ExportResult, HostAction, HostContext, deliver_save, dirty_reporter,
    emit_failed, emit_ready, emit_theme, install_host_rpc, js_from_json, json_from_js,
    listen_open_and_theme, sleep_ms, spawn_rpc_promise,
};
use crate::theme;

const MAX_PASTED_BYTES: f64 = (200u32 << 20) as f64;
const MAX_PASTED_PICTURES: u32 = 20;
const MAX_STORED_PREFS: usize = 4 << 20;
const LOADING_ID: &str = "fogbreak_loading";

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

thread_local! {
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static WGPU_INIT_BUSY: RefCell<bool> = const { RefCell::new(false) };
    static SHARED_WORD: RefCell<Option<Rc<RefCell<SharedWordState>>>> = const { RefCell::new(None) };
}

fn normalize_word_slice(slice: PanelSlice) -> PanelSlice {
    match slice {
        PanelSlice::Full
        | PanelSlice::Viewport
        | PanelSlice::Outliner
        | PanelSlice::Inspector
        | PanelSlice::Toolbar => slice,
        _ => PanelSlice::Full,
    }
}

fn query_string() -> String {
    web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
}

async fn shared_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    while WGPU_INIT_BUSY.with(|b| *b.borrow()) {
        sleep_ms(4).await;
    }
    if let Some(existing) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(existing);
    }
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = true);
    let res = init_wgpu_existing(canvas, webgl_only).await;
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = false);
    if let Ok(ref existing) = res {
        SHARED_WGPU.with(|cell| *cell.borrow_mut() = Some(existing.clone()));
    }
    res
}

async fn init_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    let mut backends = if webgl_only {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    if backends.contains(eframe::wgpu::Backends::BROWSER_WEBGPU) {
        let is_secure = web_sys::window().is_some_and(|w| w.is_secure_context());
        if !is_secure {
            backends.remove(eframe::wgpu::Backends::BROWSER_WEBGPU);
        }
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config(),
        backend_options: eframe::wgpu::BackendOptions::default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: 8192,
        ..base_limits
    }
    .or_worse_values_from(&adapter.limits());
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-word shared wgpu device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    Ok(eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    })
}

pub struct SharedWordState {
    pub app: Option<Rc<RefCell<WordApp>>>,
    pub settings: Option<SharedSettings<Prefs>>,
    pub registry: MountRegistry,
    pub runners: HashMap<String, eframe::WebRunner>,
    pub canvases: HashMap<String, HtmlCanvasElement>,
    pub contexts: HashMap<String, egui::Context>,
    pub req_tx: Sender<ControlRequest>,
    pub req_rx: Option<Receiver<ControlRequest>>,
    pub opens: Option<IntakeSender>,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
    pub revision: u64,
    pub last_verb: String,
    pub initializing: bool,
    pub rpc_installed: bool,
}

impl SharedWordState {
    fn new(dark: bool) -> Self {
        let (req_tx, req_rx) = channel();
        Self {
            app: None,
            settings: None,
            registry: MountRegistry::default(),
            runners: HashMap::new(),
            canvases: HashMap::new(),
            contexts: HashMap::new(),
            req_tx,
            req_rx: Some(req_rx),
            opens: None,
            actions: ActionQueue::default(),
            dark_state: Arc::new(Mutex::new(dark)),
            revision: 1,
            last_verb: String::from("init"),
            initializing: false,
            rpc_installed: false,
        }
    }

    fn is_logic_owner(&self, handle_id: &str) -> bool {
        self.registry
            .active_handles()
            .into_iter()
            .find(|r| r.state == MountLifecycleState::Mounted)
            .is_some_and(|r| r.handle_id == handle_id)
    }

    fn bump_revision(&mut self, verb: &str) {
        self.revision = self.revision.saturating_add(1);
        self.last_verb = verb.to_string();
    }
}

fn get_or_create_shared(dark: bool) -> Rc<RefCell<SharedWordState>> {
    SHARED_WORD.with(|cell| {
        if let Some(existing) = cell.borrow().as_ref() {
            return Rc::clone(existing);
        }
        let created = Rc::new(RefCell::new(SharedWordState::new(dark)));
        *cell.borrow_mut() = Some(Rc::clone(&created));
        created
    })
}

struct WordSliceView {
    shared: Rc<RefCell<SharedWordState>>,
    handle_id: String,
    slice: PanelSlice,
    embedded: bool,
}

impl SliceApp for WordSliceView {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(self.slice, |r| r.panel_slice)
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        let normalized = normalize_word_slice(slice);
        self.slice = normalized;
        let _ = self.shared.borrow_mut().registry.set_panel_slice(&self.handle_id, normalized);
    }

    fn embedded_chrome(&self) -> bool {
        self.embedded
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.embedded = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        hit_test_shared(&self.shared, query, self.panel_slice())
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        readback_receipt_shared(&self.shared, verb)
    }
}

fn boxes_intersect(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2].max(0.0);
    let ay1 = a[1] + a[3].max(0.0);
    let bx1 = b[0] + b[2].max(0.0);
    let by1 = b[1] + b[3].max(0.0);
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

fn norm_rect(x: f32, y: f32, w: f32, h: f32, page_w: f32, page_h: f32) -> [f32; 4] {
    let pw = page_w.max(1.0);
    let ph = page_h.max(1.0);
    [
        (x / pw).clamp(0.0, 1.0),
        (y / ph).clamp(0.0, 1.0),
        (w.max(0.0) / pw).clamp(0.0, 1.0),
        (h.max(0.0) / ph).clamp(0.0, 1.0),
    ]
}

fn push_placed_hit(
    item: &Placed,
    page_idx: usize,
    page_w: f32,
    page_h: f32,
    query_box: [f32; 4],
    hits: &mut Vec<HitTarget>,
) {
    match item {
        Placed::Lines { path, para, l0, l1, x, y, .. } => {
            if let Some(first_line) = para.lines.get(*l0) {
                let last_idx = l1.saturating_sub(1).min(para.lines.len().saturating_sub(1));
                let last_line = &para.lines[last_idx];
                let h = (last_line.top + last_line.height - first_line.top).max(12.0);
                let w = para.lines[*l0..=last_idx]
                    .iter()
                    .filter_map(|l| l.xs.last().copied())
                    .fold(120.0f32, f32::max);
                let bounds = norm_rect(*x, *y, w, h, page_w, page_h);
                if boxes_intersect(bounds, query_box) {
                    hits.push(HitTarget {
                        node_id: format!("p{page_idx}:para:{path:?}:{l0}"),
                        kind: "paragraph".to_string(),
                        label: format!("Paragraph ({} runs)", para.styles.len()),
                        bounds_norm: bounds,
                        metadata: json!({
                            "page": page_idx,
                            "lineStart": l0,
                            "lineEnd": l1,
                            "runCount": para.styles.len(),
                        }),
                    });
                }
            }
        }
        Placed::Cell { rect, table, row, cell, covered, .. } if !covered => {
            let bounds = norm_rect(rect.x, rect.y, rect.w, rect.h, page_w, page_h);
            if boxes_intersect(bounds, query_box) {
                hits.push(HitTarget {
                    node_id: format!("p{page_idx}:table:{table:?}:r{row}c{cell}"),
                    kind: "table_cell".to_string(),
                    label: format!("Table R{}C{}", row + 1, cell + 1),
                    bounds_norm: bounds,
                    metadata: json!({ "page": page_idx, "row": row, "col": cell }),
                });
            }
        }
        Placed::Image { rect, media, path, .. } => {
            let bounds = norm_rect(rect.x, rect.y, rect.w, rect.h, page_w, page_h);
            if boxes_intersect(bounds, query_box) {
                hits.push(HitTarget {
                    node_id: format!("p{page_idx}:image:{path:?}:{media}"),
                    kind: "image".to_string(),
                    label: format!("Image {media}"),
                    bounds_norm: bounds,
                    metadata: json!({ "page": page_idx, "media": media }),
                });
            }
        }
        Placed::Shape { rect, alt, .. } => {
            let bounds = norm_rect(rect.x, rect.y, rect.w, rect.h, page_w, page_h);
            if boxes_intersect(bounds, query_box) {
                hits.push(HitTarget {
                    node_id: format!("p{page_idx}:shape:{}", hits.len()),
                    kind: "shape".to_string(),
                    label: if alt.is_empty() { "Shape".to_string() } else { alt.clone() },
                    bounds_norm: bounds,
                    metadata: json!({ "page": page_idx }),
                });
            }
        }
        Placed::Graphic { rect, path, off, .. } => {
            let bounds = norm_rect(rect.x, rect.y, rect.w, rect.h, page_w, page_h);
            if boxes_intersect(bounds, query_box) {
                hits.push(HitTarget {
                    node_id: format!("p{page_idx}:graphic:{path:?}:{off}"),
                    kind: "graphic".to_string(),
                    label: "Chart / Diagram".to_string(),
                    bounds_norm: bounds,
                    metadata: json!({ "page": page_idx, "offset": off }),
                });
            }
        }
        Placed::Object { rect, path, off, .. } => {
            let bounds = norm_rect(rect.x, rect.y, rect.w, rect.h, page_w, page_h);
            if boxes_intersect(bounds, query_box) {
                hits.push(HitTarget {
                    node_id: format!("p{page_idx}:object:{path:?}:{off}"),
                    kind: "object".to_string(),
                    label: "Floating Object".to_string(),
                    bounds_norm: bounds,
                    metadata: json!({ "page": page_idx, "offset": off }),
                });
            }
        }
        _ => {}
    }
}

pub fn hit_test_shared(
    shared: &Rc<RefCell<SharedWordState>>,
    query: &HitTestBox,
    default_slice: PanelSlice,
) -> HitTestResult {
    let slice = query.panel_slice.unwrap_or(default_slice);
    let qbox = [query.x, query.y, query.width, query.height];
    let mut hits = Vec::new();
    let app_opt = shared.borrow().app.as_ref().map(Rc::clone);
    if let Some(app_rc) = app_opt
        && let Ok(mut app) = app_rc.try_borrow_mut()
    {
        let layout = app.session.layout();
        if let Some((page_idx, page)) = layout.pages.iter().enumerate().next() {
            for item in &page.items {
                push_placed_hit(item, page_idx, page.w, page.h, qbox, &mut hits);
            }
        }
        if hits.is_empty() {
            let total = app.session.doc.body.len().max(1) as f32;
            for (idx, block) in app.session.doc.body.iter().enumerate() {
                let y = idx as f32 / total;
                let h = 1.0 / total;
                let bounds = [0.05, y, 0.9, h];
                if boxes_intersect(bounds, qbox) {
                    match block.as_ref() {
                        Block::Para(p) => hits.push(HitTarget {
                            node_id: format!("body:para:{idx}"),
                            kind: "paragraph".to_string(),
                            label: p.text.chars().take(48).collect(),
                            bounds_norm: bounds,
                            metadata: json!({ "block": idx, "runs": p.runs.len() }),
                        }),
                        Block::Table(t) => hits.push(HitTarget {
                            node_id: format!("body:table:{idx}"),
                            kind: "table".to_string(),
                            label: format!("Table ({}x{})", t.rows.len(), t.grid.len()),
                            bounds_norm: bounds,
                            metadata: json!({ "block": idx, "rows": t.rows.len(), "cols": t.grid.len() }),
                        }),
                    }
                }
            }
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: slice,
        bbox_norm: qbox,
        hits,
    }
}

pub fn readback_receipt_shared(
    shared: &Rc<RefCell<SharedWordState>>,
    verb: &str,
) -> ReadbackVerifiedReceipt {
    let st = shared.borrow();
    let mut failing = Vec::new();
    let app_opt = st.app.as_ref().map(Rc::clone);
    let rev = st.revision;
    drop(st);
    if let Some(app_rc) = app_opt {
        if let Ok(mut app) = app_rc.try_borrow_mut() {
            let layout = app.session.layout();
            if layout.pages.is_empty() {
                failing.push("wordcraft layout produced zero pages".to_string());
            }
        } else {
            failing.push("wordcraft app state currently borrowed".to_string());
        }
    } else {
        failing.push("wordcraft app not initialized".to_string());
    }
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision: rev,
        checksum_sha256: None,
    }
}

struct OverlayFiles {
    inner: Arc<BrowserFiles>,
    canvas: HtmlCanvasElement,
    answers: Mutex<HashMap<u64, Picked>>,
}

impl OverlayFiles {
    fn new(inner: Arc<BrowserFiles>, canvas: HtmlCanvasElement) -> Self {
        Self {
            inner,
            canvas,
            answers: Mutex::new(HashMap::new()),
        }
    }
}

impl Files for OverlayFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        self.inner.pick(request)
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        if let Some(ans) = self.answers.lock().unwrap_or_else(|e| e.into_inner()).remove(&id.0) {
            return Some(ans);
        }
        self.inner.take_answer(id)
    }

    fn forget(&self, id: PickId) {
        if self.answers.lock().unwrap_or_else(|e| e.into_inner()).remove(&id.0).is_none() {
            self.inner.forget(id);
        }
    }

    fn pending_pick(&self) -> Option<PendingPick> {
        self.inner.pending_pick()
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        self.inner.read(path)
    }

    fn write(&self, path: &Path, bytes: &[u8], intent: WriteIntent) -> Result<bool, FileError> {
        self.inner.write(path, bytes, intent)
    }

    fn last_folder(&self, purpose: &str) -> Option<PathBuf> {
        self.inner.last_folder(purpose)
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        let name = request.file_name.unwrap_or_else(|| "Document.docx".to_string());
        deliver_save(&self.canvas, &name, request.save_as, &bytes);
        let answer = if request.save_as {
            Picked::Saved {
                path: PathBuf::from(&name),
                file_type: None,
            }
        } else {
            Picked::Downloaded(name)
        };
        let id = self.inner.pick(PickRequest::folder("overlay-save"));
        self.inner.forget(id);
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).insert(id.0, answer);
        id
    }

    fn can_pick(&self) -> bool {
        self.inner.can_pick()
    }

    fn browser_saves(&self) -> bool {
        true
    }
}

fn waker(ctx: &egui::Context) -> impl Fn() + Send + Sync + Clone + 'static {
    let ctx = ctx.clone();
    move || ctx.request_repaint()
}

fn copy_out(ctx: &egui::Context, flavors: &[Flavor]) -> Result<usize, ClipboardError> {
    let (index, text) = flavors
        .iter()
        .enumerate()
        .find(|(_, f)| f.mime == TEXT)
        .ok_or(ClipboardError::NoFormat)?;
    ctx.copy_text(String::from_utf8_lossy(&text.data).into_owned());
    Ok(index)
}

fn listen_for_pasted_pictures(late: LateOffers) -> Result<(), String> {
    let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
    let late = Rc::new(late);
    let on_paste = Closure::<dyn FnMut(ClipboardEvent)>::new(move |e: ClipboardEvent| {
        let Some(data) = e.clipboard_data() else { return };
        if !data.get_data("text").unwrap_or_default().is_empty() {
            return;
        }
        let Some(files) = data.files() else { return };
        for i in 0..files.length().min(MAX_PASTED_PICTURES) {
            let Some(file) = files.get(i) else { continue };
            if !file.type_().starts_with("image/") || file.size() > MAX_PASTED_BYTES {
                continue;
            }
            let late = late.clone();
            let mime = file.type_();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(buf) = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                    late.offer(vec![Flavor::new(mime, bytes)]);
                }
            });
        }
    });
    document
        .add_event_listener_with_callback("paste", on_paste.as_ref().unchecked_ref())
        .map_err(|e| format!("{e:?}"))?;
    on_paste.forget();
    Ok(())
}

fn export_mime(format: &str) -> &'static str {
    match format {
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "docm" => "application/vnd.ms-word.document.macroEnabled.12",
        "dotx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
        "dotm" => "application/vnd.ms-word.template.macroEnabled.12",
        "pdf" => "application/pdf",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ott" => "application/vnd.oasis.opendocument.text-template",
        "html" | "htm" => "text/html",
        "rtf" => "application/rtf",
        "md" => "text/markdown",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "png" => "image/png",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn normalize_export_name(name: Option<String>, format: &str, title: &str) -> String {
    let stem = title.trim();
    let fallback_stem = if stem.is_empty() { "Document" } else { stem };
    let base = name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{fallback_stem}.{format}"));
    if base.ends_with(&format!(".{format}")) {
        base
    } else {
        format!("{base}.{format}")
    }
}

fn perform_export(
    app: &WordApp,
    format: &str,
    name: Option<String>,
    page: u64,
    scale: f32,
) -> Result<ExportResult, String> {
    let doc_name = normalize_export_name(name, format, &app.title_stem());
    let opts = wordcraft_engine::io::ExportOptions::default();
    let bytes = if format == "png" {
        let idx = usize::try_from(page.saturating_sub(1)).unwrap_or(0);
        wordcraft_engine::io_ext::render_png(&app.session.doc, idx, scale, &opts)?
    } else {
        wordcraft_engine::io::save_bytes_opts(&doc_name, &app.session.doc, &opts)?
    };
    Ok(ExportResult {
        name: doc_name,
        mime: export_mime(format).to_string(),
        bytes,
    })
}

fn open_settings() -> SharedSettings<Prefs> {
    let options = OpenOptions::new(Location::Dir("fogbreak-word".into()))
        .files(Arc::new(LocalStorageFiles::new(MAX_STORED_PREFS)))
        .debounce(std::time::Duration::ZERO);
    let (store, _report) = SettingsStore::open_with(options);
    SharedSettings::new(store)
}

fn init_single_word_app(
    cc: &eframe::CreationContext<'_>,
    canvas: &HtmlCanvasElement,
    shared: &Rc<RefCell<SharedWordState>>,
) -> (Rc<RefCell<WordApp>>, SharedSettings<Prefs>, IntakeSender) {
    let existing = {
        let st = shared.borrow();
        (st.app.clone(), st.settings.clone(), st.opens.clone())
    };
    if let (Some(app), Some(settings), Some(opens)) = existing {
        let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        theme::apply_palette(&cc.egui_ctx, dark);
        return (app, settings, opens);
    }

    let ctx = cc.egui_ctx.clone();
    let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
    theme::apply_palette(&ctx, dark);
    theme::sync_document_theme(dark);

    let frame_ctx = ctx.clone();
    let copy_ctx = ctx.clone();
    let event_clipboard = EventClipboard::new(
        move || frame_ctx.cumulative_frame_nr(),
        move |flavors| copy_out(&copy_ctx, flavors),
    )
    .with_wake(waker(&ctx));
    let _ = listen_for_pasted_pictures(event_clipboard.late_offers());

    let region = wordcraft_ui_egui::i18n::system_region();
    let settings = open_settings();
    let lang = wordcraft_ui_egui::i18n::Lang::from_pref(&settings.lock().get().language);
    let spec = InstallSpec::new(craft::host::target::ShellInfo::current(), Arc::new(NoWindows))
        .app_id(ENGINE_ID)
        .system(SystemReader::start(waker(&ctx)))
        .clipboard(Clipboard::new(event_clipboard));
    let _ = embed::install(&ctx, spec, &wordcraft_ui_egui::ui_fonts(lang));

    let browser = Arc::new(BrowserFiles::new(waker(&ctx)));
    let files: Arc<dyn Files> = Arc::new(OverlayFiles::new(browser, canvas.clone()));
    let host = Arc::new(
        Host::builder(wordcraft_ui_egui::APP)
            .i18n(wordcraft_ui_egui::i18n::catalogs())
            .files(files)
            .settings(Arc::new(settings.clone()))
            .lang(lang.craft_lang())
            .build(),
    );
    let (intake, sender) = FileIntake::new(Wake::new(waker(&ctx)));
    let sample = query_string().contains("sample");
    let doc = if sample {
        wordcraft_engine::sample::sample_document()
    } else {
        wordcraft_engine::blank_document(&region)
    };
    let mut session = Session::new(doc);
    session.system_region = region;
    let services = Services {
        print: Some(Spool::new(host.jobs_shared().clone())),
        intake: Some(intake),
        on_dirty: Some(dirty_reporter(canvas.clone())),
        ..Default::default()
    };
    let req_rx = shared.borrow_mut().req_rx.take();
    let mut app = WordApp::new(session, services)
        .with_host(host)
        .with_settings(settings.clone());
    if let Some(rx) = req_rx {
        app = app.with_control(ControlChannel::new(rx));
    }
    app.autosave = false;
    let mode = if dark { "dark" } else { "light" };
    let _ = app.run("ui.theme", json!({ "value": mode }));
    if !sample {
        app.start_screen();
    }

    let app_rc = Rc::new(RefCell::new(app));
    {
        let mut st = shared.borrow_mut();
        st.app = Some(Rc::clone(&app_rc));
        st.settings = Some(settings.clone());
        st.opens = Some(sender.clone());
    }
    (app_rc, settings, sender)
}

struct WebSliceShell {
    handle_id: String,
    shared: Rc<RefCell<SharedWordState>>,
    app: Rc<RefCell<WordApp>>,
    settings: SharedSettings<Prefs>,
    opens: IntakeSender,
    canvas: HtmlCanvasElement,
    chrome: EmbeddedChrome,
}

impl WebSliceShell {
    fn handle_actions(&self, ctx: &egui::Context, app: &mut WordApp) {
        let actions = self.shared.borrow().actions.drain();
        for action in actions {
            match action {
                HostAction::SetTheme(dark) => {
                    *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner()) = dark;
                    let mode = if dark { "dark" } else { "light" };
                    let _ = app.run("ui.theme", json!({ "value": mode }));
                    theme::apply_palette(ctx, dark);
                    theme::sync_document_theme(dark);
                    emit_theme(&self.canvas, dark);
                    self.shared.borrow_mut().bump_revision("theme.set");
                }
                HostAction::Export {
                    format,
                    name,
                    page,
                    scale,
                    deliver_save: do_save,
                    slot,
                } => {
                    let result = perform_export(app, &format, name, page, scale);
                    if do_save
                        && let Ok(ref res) = result
                    {
                        deliver_save(&self.canvas, &res.name, false, &res.bytes);
                    }
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    self.shared.borrow_mut().bump_revision("io.export");
                }
            }
        }
    }

    fn render_outliner(app: &mut WordApp, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Document Outline");
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut target_idx: Option<usize> = None;
                for (idx, block) in app.session.doc.body.iter().enumerate() {
                    let label = match block.as_ref() {
                        Block::Para(p) => {
                            let preview: String = p.text.chars().take(60).collect();
                            if preview.trim().is_empty() {
                                format!("¶ Paragraph {}", idx + 1)
                            } else {
                                format!("¶ {preview}")
                            }
                        }
                        Block::Table(t) => format!("⊞ Table ({}x{})", t.rows.len(), t.grid.len()),
                    };
                    if ui.selectable_label(false, label).clicked() {
                        target_idx = Some(idx + 1);
                    }
                }
                if let Some(p) = target_idx {
                    let _ = app.run("edit.goTo", json!({ "what": "page", "which": p }));
                }
            });
        });
    }

    fn render_inspector(app: &mut WordApp, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Word Inspector");
            ui.separator();
            let blocks = app.session.doc.body.len();
            let comments = app.session.doc.comments.len();
            let zoom_pct = (app.canvas.zoom() * 100.0).round();
            ui.label(format!("Title: {}", app.title_stem()));
            ui.label(format!("Blocks: {blocks}"));
            ui.label(format!("Comments: {comments}"));
            ui.label(format!("Zoom: {zoom_pct}%"));
            ui.label(format!("Dirty: {}", app.session.dirty));
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Zoom 100%").clicked() {
                    let _ = app.run("view.zoom", json!({ "percent": 100 }));
                }
                if ui.button("Inspect JSON").clicked() {
                    let _ = app.run("document.inspect", json!({}));
                }
            });
        });
    }
}

impl eframe::App for WebSliceShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let is_owner = self.shared.borrow().is_logic_owner(&self.handle_id);
        let dark = *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut app) = self.app.try_borrow_mut() {
            if self.chrome.suppress_native_menus() {
                app.ui.backstage = false;
                app.ui.quick_access_toolbar = false;
            }
            if is_owner {
                self.handle_actions(ctx, &mut app);
                app.logic(ctx);
                self.settings.lock().tick(web_time::Instant::now());
            }
        }
        if ctx.global_style().visuals.dark_mode != dark {
            theme::apply_palette(ctx, dark);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let is_focused = ctx.input(|i| i.focused);
        if is_focused {
            let _ = self.shared.borrow_mut().registry.focus_viewport(&self.handle_id);
        }
        for f in std::mem::take(&mut raw.dropped_files) {
            let sender = self.opens.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let name = f
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "dropped.docx".into());
                if let Ok(bytes) = f.bytes_async().await {
                    let file = craft::platform::open::DroppedFile {
                        path: None,
                        name,
                        bytes: Some(Arc::from(bytes)),
                    };
                    sender.dropped(vec![file]);
                }
            });
        }
        if let Ok(mut app) = self.app.try_borrow_mut() {
            embed::before_input(ctx, |out| app.frame_input(out));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let slice = self
            .shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        let Ok(mut app) = self.app.try_borrow_mut() else {
            return;
        };
        match slice {
            PanelSlice::Full => app.ui(ui),
            PanelSlice::Viewport => {
                egui::CentralPanel::default().show(ui, |ui| {
                    wordcraft_ui_egui::canvas::show(&mut app, ui);
                });
            }
            PanelSlice::Toolbar => {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = wordcraft_ui_egui::ribbon::show(&mut app, ui);
                });
            }
            PanelSlice::Outliner => Self::render_outliner(&mut app, ui),
            PanelSlice::Inspector => Self::render_inspector(&mut app, ui),
            _ => app.ui(ui),
        }
    }
}

fn make_host_ctx(
    shared: &Rc<RefCell<SharedWordState>>,
    canvas: &HtmlCanvasElement,
    ctx: &egui::Context,
    opens: &IntakeSender,
) -> HostContext {
    let st = shared.borrow();
    let shared_hit = Rc::clone(shared);
    let shared_rb = Rc::clone(shared);
    HostContext {
        canvas: canvas.clone(),
        ctx: ctx.clone(),
        requests: st.req_tx.clone(),
        opens: opens.clone(),
        actions: st.actions.clone(),
        dark_state: st.dark_state.clone(),
        on_hit_test: Some(Rc::new(move |query| {
            let slice = query.panel_slice.unwrap_or(PanelSlice::Full);
            hit_test_shared(&shared_hit, &query, slice)
        })),
        on_readback: Some(Rc::new(move |verb| readback_receipt_shared(&shared_rb, verb))),
    }
}

async fn start_runner_on_canvas(
    shared: &Rc<RefCell<SharedWordState>>,
    handle_id: &str,
    canvas: &HtmlCanvasElement,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> Result<(), String> {
    let existing = shared_wgpu_existing(canvas, webgl_only).await?;
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);

    let shared_c = Rc::clone(shared);
    let handle_c = handle_id.to_string();
    let canvas_c = canvas.clone();
    let runner = eframe::WebRunner::new();
    let runner_clone = runner.clone();
    runner
        .start(
            canvas.clone(),
            options,
            Box::new(move |cc| {
                let (app, settings, opens) = init_single_word_app(cc, &canvas_c, &shared_c);
                let ctx = cc.egui_ctx.clone();
                let host_ctx = make_host_ctx(&shared_c, &canvas_c, &ctx, &opens);
                listen_open_and_theme(&host_ctx);
                let mut st = shared_c.borrow_mut();
                st.contexts.insert(handle_c.clone(), ctx);
                st.canvases.insert(handle_c.clone(), canvas_c.clone());
                if !st.rpc_installed {
                    st.rpc_installed = true;
                    install_host_rpc(host_ctx);
                }
                Ok(Box::new(WebSliceShell {
                    handle_id: handle_c,
                    shared: Rc::clone(&shared_c),
                    app,
                    settings,
                    opens,
                    canvas: canvas_c,
                    chrome,
                }))
            }),
        )
        .await
        .map_err(|e| format!("{e:?}"))?;

    shared
        .borrow_mut()
        .runners
        .insert(handle_id.to_string(), runner_clone);
    Ok(())
}

fn sync_js_handle_fields(obj: &js_sys::Object, shared: &Rc<RefCell<SharedWordState>>, handle_id: &str) {
    if let Some(rec) = shared.borrow().registry.get(handle_id) {
        let state_str = match rec.state {
            MountLifecycleState::Mounted => "mounted",
            MountLifecycleState::Parked => "parked",
            MountLifecycleState::Disposed => "disposed",
        };
        let _ = js_sys::Reflect::set(obj, &"panelSlice".into(), &rec.panel_slice.as_str().into());
        let _ = js_sys::Reflect::set(obj, &"state".into(), &state_str.into());
    }
}

fn set_handle_fn0(obj: &js_sys::Object, name: &str, f: impl Fn() -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn() -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn1(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn2(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue, JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn3(
    obj: &js_sys::Object,
    name: &str,
    f: impl Fn(JsValue, JsValue, JsValue) -> JsValue + 'static,
) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn build_js_mount_handle(
    shared: Rc<RefCell<SharedWordState>>,
    handle_id: String,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> JsValue {
    let obj = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&obj, &"handleId".into(), &handle_id.clone().into());
    let _ = js_sys::Reflect::set(&obj, &"engineId".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&obj, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(&obj, &"requiresCoopCoep".into(), &false.into());
    let _ = js_sys::Reflect::set(&obj, &"embeddedChrome".into(), &chrome.enabled.into());
    sync_js_handle_fields(&obj, &shared, &handle_id);

    install_handle_lifecycle(&obj, &shared, &handle_id, chrome, webgl_only);
    install_handle_rpc(&obj, &shared, &handle_id);
    obj.into()
}

fn install_handle_lifecycle(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedWordState>>,
    handle_id: &str,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "park", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.park(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "resume", move |next_canvas| {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let canvas = next_canvas
                .dyn_into::<HtmlCanvasElement>()
                .ok()
                .or_else(|| s.borrow().canvases.get(&hid).cloned())
                .ok_or_else(|| js_sys::Error::new("missing canvas for resume"))?;
            s.borrow_mut().registry.resume(&hid);
            start_runner_on_canvas(&s, &hid, &canvas, chrome, webgl_only)
                .await
                .map_err(|e| js_sys::Error::new(&e))?;
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn3(obj, "resize", move |w_val, h_val, dpr_val| {
        let w = w_val.as_f64().unwrap_or(0.0) as f32;
        let h = h_val.as_f64().unwrap_or(0.0) as f32;
        let dpr = dpr_val.as_f64().unwrap_or(1.0) as f32;
        let mut st = s.borrow_mut();
        st.registry.resize(&hid, w, h, dpr);
        if let Some(ctx) = st.contexts.get(&hid) {
            ctx.request_repaint();
        }
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "setPanelSlice", move |slice_val| {
        let raw = slice_val.as_string().unwrap_or_default();
        let slice = normalize_word_slice(PanelSlice::parse(&raw).unwrap_or(PanelSlice::Full));
        {
            let mut st = s.borrow_mut();
            st.registry.set_panel_slice(&hid, slice);
            if let Some(ctx) = st.contexts.get(&hid) {
                ctx.request_repaint();
            }
        }
        sync_js_handle_fields(&obj_c, &s, &hid);
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "dispose", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.dispose(&hid);
                st.contexts.remove(&hid);
                st.canvases.remove(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });
}

fn install_handle_rpc(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedWordState>>,
    handle_id: &str,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "execute", move |cmd, params| {
        let st = s.borrow();
        let (Some(canvas), Some(ctx), Some(opens)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
            st.opens.clone(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx, &opens);
        let p = json!({
            "command": cmd.as_string().unwrap_or_default(),
            "params": json_from_js(&params),
        });
        s.borrow_mut().bump_revision("execute");
        spawn_rpc_promise(host, "execute".to_string(), p, JsValue::NULL).into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "rpc", move |method_val, params| {
        let method = method_val.as_string().unwrap_or_default();
        let p = json_from_js(&params);
        if method == "selection.hitTest" {
            let slice = s
                .borrow()
                .registry
                .get(&hid)
                .map_or(PanelSlice::Full, |r| r.panel_slice);
            let query = crate::host_bridge::parse_hit_test_box(&p);
            let res = hit_test_shared(&s, &query, slice);
            let val = js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        if method == "beforeStop.readbackReceipt" {
            let verb = p.get("verb").and_then(Value::as_str).unwrap_or("batch");
            let receipt = readback_receipt_shared(&s, verb);
            let val = js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        let st = s.borrow();
        let (Some(canvas), Some(ctx), Some(opens)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
            st.opens.clone(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx, &opens);
        if method == "io.import" || method == "open" || method == "io.export" {
            s.borrow_mut().bump_revision(&method);
        }
        spawn_rpc_promise(host, method, p, params).into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn1(obj, "hitTest", move |params| {
        let p = json_from_js(&params);
        let slice = s
            .borrow()
            .registry
            .get(&hid)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        let query = crate::host_bridge::parse_hit_test_box(&p);
        let res = hit_test_shared(&s, &query, slice);
        js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null))
    });

    let s = Rc::clone(shared);
    set_handle_fn1(obj, "readbackReceipt", move |verb_val| {
        let verb = verb_val.as_string().unwrap_or_else(|| "batch".to_string());
        let receipt = readback_receipt_shared(&s, &verb);
        js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null))
    });
}

async fn mount_canvas_impl(canvas: HtmlCanvasElement, opts: JsValue) -> Result<JsValue, JsValue> {
    let mut mount_opts = MountOptions::from_json(&json_from_js(&opts));
    mount_opts.engine_id = ENGINE_ID.to_string();
    mount_opts.panel_slice = normalize_word_slice(mount_opts.panel_slice);
    let chrome = if mount_opts.embedded_chrome {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    };
    let webgl_only = query_string().contains("webgl");
    let shared = get_or_create_shared(mount_opts.dark);

    while shared.borrow().initializing {
        sleep_ms(4).await;
    }
    let needs_init = shared.borrow().app.is_none();
    if needs_init {
        shared.borrow_mut().initializing = true;
    }

    let rec = shared.borrow_mut().registry.mount(&mount_opts);
    let start_res = start_runner_on_canvas(&shared, &rec.handle_id, &canvas, chrome, webgl_only).await;
    if needs_init {
        shared.borrow_mut().initializing = false;
    }
    if let Err(err) = start_res {
        shared.borrow_mut().registry.dispose(&rec.handle_id);
        emit_failed(&canvas, &err);
        return Err(js_sys::Error::new(&err).into());
    }
    emit_ready(&canvas);
    Ok(build_js_mount_handle(shared, rec.handle_id, chrome, webgl_only))
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    wasm_bindgen_futures::future_to_promise(async move { mount_canvas_impl(canvas, opts).await })
}

pub fn boot_auto_mount(document: web_sys::Document, canvas: HtmlCanvasElement) {
    wasm_bindgen_futures::spawn_local(async move {
        let dark = theme::initial_dark_mode();
        let opts = js_from_json(&json!({
            "engineId": ENGINE_ID,
            "panelSlice": "full",
            "embeddedChrome": false,
            "dark": dark,
        }));
        let res = mount_canvas_impl(canvas.clone(), opts).await;
        if let Some(el) = document.get_element_by_id(LOADING_ID) {
            match &res {
                Ok(_) => el.remove(),
                Err(e) => el.set_inner_html(&format!("<p>Fogbreak Word failed to start: {e:?}</p>")),
            }
        }
    });
}
