//! Multi-mount `mount_canvas` entrypoint and `SliceApp` views for `fogbreak-light`.
#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};

use fogbreak_craft_mount::{
    HitTestBox, HitTestResult, MountHandleRecord, MountLifecycleState, MountOptions,
    MountRegistry, PanelSlice, REQUIRES_COOP_COEP, ReadbackVerifiedReceipt, SliceApp,
    ViewportInputMap, WgpuSetupMode,
};
use lightcraft_engine::Session;
use lightcraft_ui_egui::state::ViewMode;
use lightcraft_ui_egui::{LightcraftApp, Services, control, panels, pick};
use lightcraft_web::store::{Originals, content_hash};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use web_sys::HtmlCanvasElement;

use crate::{host_bridge, theme};

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

pub struct SharedLightState {
    pub app: LightcraftApp,
    pub bridge: host_bridge::SharedBridge,
    pub originals: Originals,
    pub dropped_pending: Arc<Mutex<Vec<String>>>,
    pub last_dark: bool,
    pub last_dirty: Option<(bool, Option<u64>, Option<String>)>,
    pub ready_emitted: bool,
    pub host_obj: Option<js_sys::Object>,
    pub logic_owner_handle: Option<String>,
}

struct SliceEntry {
    canvas: HtmlCanvasElement,
    panel_slice: PanelSlice,
    embedded_chrome: bool,
    input_map: ViewportInputMap,
    runner: eframe::WebRunner,
    egui_ctx: Option<egui::Context>,
    parked: bool,
    disposed: bool,
}

thread_local! {
    static SHARED_STATE: RefCell<Option<Rc<RefCell<SharedLightState>>>> = const { RefCell::new(None) };
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static REGISTRY: RefCell<MountRegistry> = RefCell::new(MountRegistry::default());
    static SLICES: RefCell<HashMap<String, Rc<RefCell<SliceEntry>>>> = RefCell::new(HashMap::new());
}

async fn ensure_existing_wgpu(
    canvas: &HtmlCanvasElement,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    if let Some(cached) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(cached);
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL,
        flags: eframe::wgpu::InstanceFlags::from_build_config().with_env(),
        backend_options: eframe::wgpu::BackendOptions::from_env_or_default(),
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
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let max_tex = 8192.min(adapter.limits().max_texture_dimension_2d);
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: max_tex,
        ..base_limits
    };
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-light-wgpu-device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    let existing = eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|cell| {
        *cell.borrow_mut() = Some(existing.clone());
    });
    Ok(existing)
}

fn web_options_existing(existing: eframe::egui_wgpu::WgpuSetupExisting) -> eframe::WebOptions {
    let mut options = eframe::WebOptions::default();
    options.renderer = eframe::Renderer::Wgpu;
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);
    options
}

pub fn normalize_mount_options(opts: &JsValue) -> MountOptions {
    let raw = host_bridge::from_js(opts);
    let mut normalized = serde_json::Map::new();
    if let Some(obj) = raw.as_object() {
        for (k, v) in obj {
            normalized.insert(k.clone(), v.clone());
        }
        copy_if_present(obj, &mut normalized, "panelSlice", "panel_slice");
        copy_if_present(obj, &mut normalized, "embeddedChrome", "embedded_chrome");
        copy_if_present(obj, &mut normalized, "devicePixelRatio", "device_pixel_ratio");
        copy_if_present(obj, &mut normalized, "viewportId", "viewport_id");
        copy_if_present(
            obj,
            &mut normalized,
            "wgpuExistingHandle",
            "wgpu_existing_handle",
        );
        copy_if_present(obj, &mut normalized, "audioHostId", "audio_host_id");
        copy_if_present(
            obj,
            &mut normalized,
            "audioSampleRateHz",
            "audio_sample_rate_hz",
        );
        copy_if_present(obj, &mut normalized, "engineId", "engine_id");
        if !normalized.contains_key("dark") {
            let dark = obj
                .get("theme")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("dark"))
                .unwrap_or_else(theme::initial_dark_mode);
            normalized.insert("dark".to_string(), json!(dark));
        }
    } else {
        normalized.insert("dark".to_string(), json!(theme::initial_dark_mode()));
    }
    normalized.insert("engine_id".to_string(), json!(host_bridge::ENGINE_ID));
    MountOptions::from_json(&Value::Object(normalized))
}

fn copy_if_present(
    src: &serde_json::Map<String, Value>,
    dst: &mut serde_json::Map<String, Value>,
    camel: &str,
    snake: &str,
) {
    if !dst.contains_key(snake)
        && let Some(val) = src.get(camel)
    {
        dst.insert(snake.to_string(), val.clone());
    }
}

pub struct LightSliceApp {
    handle_id: String,
    shared: Rc<RefCell<SharedLightState>>,
    entry: Rc<RefCell<SliceEntry>>,
    fonts_ready_local: bool,
}

impl SliceApp for LightSliceApp {
    fn engine_id(&self) -> &'static str {
        host_bridge::ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.entry.borrow().panel_slice
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        let mut entry = self.entry.borrow_mut();
        entry.panel_slice = slice;
        entry.input_map.panel_slice = slice;
    }

    fn embedded_chrome(&self) -> bool {
        self.entry.borrow().embedded_chrome
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.entry.borrow_mut().embedded_chrome = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        let slice = self.panel_slice();
        let state = self.shared.borrow();
        host_bridge::hit_test_app(&state.app, slice, query)
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        let state = self.shared.borrow();
        host_bridge::build_readback_receipt(&state.app, verb)
    }
}

impl LightSliceApp {
    fn is_active_logic_owner(&self) -> bool {
        let mut state = self.shared.borrow_mut();
        match &state.logic_owner_handle {
            Some(owner) if owner == &self.handle_id => true,
            Some(owner) => {
                let alive = REGISTRY.with(|r| {
                    r.borrow()
                        .get(owner)
                        .is_some_and(|rec| rec.state == MountLifecycleState::Mounted)
                });
                if !alive {
                    state.logic_owner_handle = Some(self.handle_id.clone());
                    true
                } else {
                    false
                }
            }
            None => {
                state.logic_owner_handle = Some(self.handle_id.clone());
                true
            }
        }
    }

    fn enqueue_dropped_files(state: &mut SharedLightState, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for file in dropped {
            let originals = state.originals.clone();
            let pending = Arc::clone(&state.dropped_pending);
            let ctx_c = ctx.clone();
            let name = egui::DroppedFile::path(file.as_ref())
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("dropped.png")
                .to_string();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(bytes) = egui::DroppedFile::bytes_async(file.as_ref()).await {
                    let hash = content_hash(&bytes);
                    let path = originals.added(&name, &hash, Arc::from(bytes));
                    if let Ok(mut guard) = pending.lock() {
                        guard.push(path);
                    }
                    ctx_c.request_repaint();
                }
            });
        }
        let ready_paths = state
            .dropped_pending
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        if !ready_paths.is_empty() {
            let _ = state
                .app
                .run("library.import", json!({ "paths": ready_paths }));
            ctx.request_repaint();
        }
    }

    fn sync_dirty_event(state: &mut SharedLightState) {
        let active_id = state.app.session.active().map(|id| id.0);
        let dirty = state.app.session.unsaved().is_some();
        let title = active_id
            .and_then(|id| {
                state
                    .app
                    .session
                    .catalog
                    .photo(lightcraft_catalog::PhotoId(id))
            })
            .map(|p| p.file_name.clone());
        let current = (dirty, active_id, title.clone());
        if state.last_dirty.as_ref() != Some(&current) {
            state.last_dirty = Some(current);
            host_bridge::emit_dirty(dirty, active_id, title.as_deref());
        }
    }
}

impl eframe::App for LightSliceApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (parked, disposed) = {
            let entry = self.entry.borrow();
            (entry.parked, entry.disposed)
        };
        if parked || disposed || !self.is_active_logic_owner() {
            return;
        }
        let mut state = self.shared.borrow_mut();
        Self::enqueue_dropped_files(&mut state, ctx);
        let bridge = state.bridge.clone();
        let dark = host_bridge::prepare_frame(&bridge, &mut state.app, ctx);
        state.app.logic(ctx);
        host_bridge::finish_frame(&bridge, &state.app);
        if dark != state.last_dark {
            state.last_dark = dark;
            theme::sync_document_theme(dark);
            theme::apply_palette(ctx, dark);
            host_bridge::emit_theme(dark);
        }
        Self::sync_dirty_event(&mut state);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let (parked, disposed) = {
            let entry = self.entry.borrow();
            (entry.parked, entry.disposed)
        };
        if parked || disposed {
            return;
        }
        let mut state = self.shared.borrow_mut();
        state.app.raw_input_hook(ctx, raw);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (parked, disposed, slice, embedded) = {
            let entry = self.entry.borrow();
            (
                entry.parked,
                entry.disposed,
                entry.panel_slice,
                entry.embedded_chrome,
            )
        };
        if parked || disposed {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut state = self.shared.borrow_mut();
        if !self.fonts_ready_local {
            self.fonts_ready_local = true;
            lightcraft_ui_egui::theme::install_fonts(&ctx);
            lightcraft_ui_egui::theme::apply(&ctx);
            theme::apply_palette(&ctx, state.last_dark);
        }

        if theme::chrome_policy(embedded).suppress_native_menus() {
            state.app.native_menu = true;
            state.app.integrated_titlebar = false;
            state.app.headless_host = true;
        } else {
            state.app.native_menu = false;
        }

        let bg = if state.last_dark {
            theme::MONTEREY_SHALE
        } else {
            theme::CARMEL_STONE
        };
        match slice {
            PanelSlice::Full => {
                state.app.ui(ui);
            }
            PanelSlice::Viewport => {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        if matches!(state.app.ui.view, ViewMode::Detail) {
                            panels::detail::show(&mut state.app, ui);
                        } else {
                            panels::grid::show(&mut state.app, ui);
                        }
                    });
            }
            PanelSlice::Layers => {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        if let Some(id) = state.app.session.active() {
                            panels::masking::show(&mut state.app, ui, id);
                        } else {
                            panels::left::show(&mut state.app, ui);
                        }
                    });
            }
            PanelSlice::Outliner => {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        panels::left::show(&mut state.app, ui);
                    });
            }
            PanelSlice::Inspector => {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        panels::right::show(&mut state.app, ui);
                    });
            }
            PanelSlice::Toolbar => {
                panels::strip::show(&mut state.app, ui);
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |_| {});
            }
            _ => {
                state.app.ui(ui);
            }
        }

        theme::apply_palette(&ctx, state.last_dark);
        if !state.ready_emitted {
            state.ready_emitted = true;
            crate::web::hide_loading();
            let (rpc_key, count) = {
                let b = state.bridge.borrow();
                (b.rpc_key.clone(), b.commands.len())
            };
            host_bridge::emit_ready(&rpc_key, count);
        }
    }
}

fn build_services(originals: Originals, ctx: egui::Context) -> Services {
    let orig_pick = originals.clone();
    let ctx_pick = ctx.clone();
    Services {
        picker: Some(Box::new(move |req: pick::PickRequest| {
            let (tx, rx) = mpsc::channel();
            let orig = orig_pick.clone();
            let ctx_c = ctx_pick.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let paths = run_async_picker(&req, &orig).await;
                let _ = tx.send(paths);
                ctx_c.request_repaint();
            });
            Ok(rx)
        })),
        write: Some(Box::new(|path: &str, bytes: &[u8]| {
            trigger_browser_download(path, bytes)
        })),
        png: Some(Box::new(host_bridge::encode_png_rgba)),
        open_url: Some(Box::new(open_browser_url)),
        ..Default::default()
    }
}

async fn run_async_picker(req: &pick::PickRequest, originals: &Originals) -> Vec<String> {
    let mut dlg = rfd::AsyncFileDialog::new();
    if let Some((label, exts)) = &req.filter {
        dlg = dlg.add_filter(label, exts);
    }
    match req.kind {
        pick::PickKind::Files => {
            let Some(handles) = dlg.pick_files().await else {
                return Vec::new();
            };
            let mut paths = Vec::with_capacity(handles.len());
            for handle in handles {
                let name = handle.file_name();
                let bytes = handle.read().await;
                let hash = content_hash(&bytes);
                paths.push(originals.added(&name, &hash, Arc::from(bytes)));
            }
            paths
        }
        pick::PickKind::File => {
            let Some(handle) = dlg.pick_file().await else {
                return Vec::new();
            };
            let name = handle.file_name();
            let bytes = handle.read().await;
            let hash = content_hash(&bytes);
            vec![originals.added(&name, &hash, Arc::from(bytes))]
        }
        pick::PickKind::Folder | pick::PickKind::Save => Vec::new(),
    }
}

fn open_browser_url(url: &str) -> Result<(), String> {
    let win = web_sys::window().ok_or("window unavailable")?;
    win.open_with_url_and_target(url, "_blank")
        .map(|_| ())
        .map_err(|_| "failed to open URL".to_string())
}

fn trigger_browser_download(path: &str, bytes: &[u8]) -> Result<(), String> {
    let doc = web_sys::window()
        .and_then(|w| w.document())
        .ok_or("document unavailable")?;
    let arr = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::of1(&arr);
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(lightcraft_web::store::mime_for(path));
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts)
        .map_err(|_| "blob creation failed".to_string())?;
    let url = web_sys::Url::create_object_url_with_blob(&blob)
        .map_err(|_| "object URL creation failed".to_string())?;
    let el = doc
        .create_element("a")
        .map_err(|_| "anchor creation failed".to_string())?;
    let anchor: web_sys::HtmlAnchorElement = el
        .dyn_into()
        .map_err(|_| "element is not anchor".to_string())?;
    let filename = lightcraft_web::store::download_name(path);
    anchor.set_href(&url);
    anchor.set_download(filename);
    if let Some(body) = doc.body() {
        let _ = body.append_child(&anchor);
        anchor.click();
        let _ = body.remove_child(&anchor);
    }
    let _ = web_sys::Url::revoke_object_url(&url);
    host_bridge::emit_save(filename, None, bytes);
    Ok(())
}

fn build_primary_state(
    ctx: &egui::Context,
    canvas: &HtmlCanvasElement,
    opts: &MountOptions,
) -> Result<Rc<RefCell<SharedLightState>>, String> {
    if let Some(existing) = SHARED_STATE.with(|s| s.borrow().clone()) {
        return Ok(existing);
    }
    theme::sync_document_theme(opts.dark);
    theme::apply_palette(ctx, opts.dark);

    let originals = Originals::default();
    let (ctrl_tx, ctrl_rx) = mpsc::channel();
    let bridge = host_bridge::new_shared(originals.clone(), ctrl_tx, opts.dark);
    host_bridge::attach_canvas(&bridge, canvas);
    let host_obj = host_bridge::install(&bridge)?;

    let mut session = if crate::web::query_param("demo")
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
    {
        Session::with_demo()
    } else {
        Session::new()
    };
    originals.install(&mut session);
    let services = build_services(originals.clone(), ctx.clone());
    let mut app = LightcraftApp::new(session, services).with_control(ctrl_rx);
    let theme_id = if opts.dark { "midnight" } else { "paper" };
    let _ = app.run("view.theme", json!({ "theme": theme_id }));
    if theme::chrome_policy(opts.embedded_chrome).suppress_native_menus() {
        app.native_menu = true;
        app.headless_host = true;
    }
    host_bridge::attach_ctx(&bridge, ctx, &app);

    let shared = Rc::new(RefCell::new(SharedLightState {
        app,
        bridge,
        originals,
        dropped_pending: Arc::new(Mutex::new(Vec::new())),
        last_dark: opts.dark,
        last_dirty: None,
        ready_emitted: false,
        host_obj: Some(host_obj),
        logic_owner_handle: None,
    }));
    SHARED_STATE.with(|s| {
        *s.borrow_mut() = Some(shared.clone());
    });
    Ok(shared)
}

fn apply_canvas_attributes(canvas: &HtmlCanvasElement, rec: &MountHandleRecord) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", host_bridge::ENGINE_ID);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-panel-slice", rec.panel_slice.as_str());
    let _ = canvas.set_attribute(
        "data-embedded-chrome",
        if rec.embedded_chrome { "true" } else { "false" },
    );
    let _ = canvas.set_attribute("data-handle-id", &rec.handle_id);
}

fn sync_handle_state(handle_obj: &js_sys::Object, state_str: &str) {
    let _ = js_sys::Reflect::set(handle_obj, &"state".into(), &JsValue::from_str(state_str));
}

fn build_mount_handle(
    rec: &MountHandleRecord,
    shared: Rc<RefCell<SharedLightState>>,
    entry: Rc<RefCell<SliceEntry>>,
) -> js_sys::Object {
    let handle = js_sys::Object::new();
    let handle_id = rec.handle_id.clone();
    let _ = js_sys::Reflect::set(&handle, &"handleId".into(), &handle_id.clone().into());
    let _ = js_sys::Reflect::set(&handle, &"engineId".into(), &host_bridge::ENGINE_ID.into());
    let _ = js_sys::Reflect::set(
        &handle,
        &"panelSlice".into(),
        &rec.panel_slice.as_str().into(),
    );
    let _ = js_sys::Reflect::set(&handle, &"state".into(), &"mounted".into());
    let _ = js_sys::Reflect::set(&handle, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(
        &handle,
        &"requiresCoopCoep".into(),
        &JsValue::from_bool(REQUIRES_COOP_COEP),
    );
    let _ = js_sys::Reflect::set(
        &handle,
        &"embeddedChrome".into(),
        &JsValue::from_bool(rec.embedded_chrome),
    );
    if let Some(host_obj) = &shared.borrow().host_obj {
        let _ = js_sys::Reflect::set(&handle, &"wasmHost".into(), host_obj);
    }

    // park() -> Promise<void>
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let shared_c = shared.clone();
        let cb = Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            REGISTRY.with(|r| {
                r.borrow_mut().park(&h_id);
            });
            let canvas = {
                let mut e = entry_c.borrow_mut();
                e.parked = true;
                e.runner.destroy();
                e.canvas.clone()
            };
            {
                let mut st = shared_c.borrow_mut();
                if st.logic_owner_handle.as_deref() == Some(&h_id) {
                    st.logic_owner_handle = None;
                }
            }
            sync_handle_state(&handle_c, "parked");
            host_bridge::emit_lifecycle(&canvas, "parked", &json!({ "handleId": h_id }));
            wasm_bindgen_futures::future_to_promise(async { Ok(JsValue::UNDEFINED) })
        });
        let _ = js_sys::Reflect::set(&handle, &"park".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // resume(canvas?) -> Promise<void>
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let shared_c = shared.clone();
        let cb = Closure::<dyn FnMut(JsValue) -> js_sys::Promise>::new(move |canvas_arg: JsValue| {
            let h_id = h_id.clone();
            let entry_c = entry_c.clone();
            let handle_c = handle_c.clone();
            let shared_c = shared_c.clone();
            wasm_bindgen_futures::future_to_promise(async move {
                let next_canvas = canvas_arg
                    .dyn_into::<HtmlCanvasElement>()
                    .unwrap_or_else(|_| entry_c.borrow().canvas.clone());
                let existing = ensure_existing_wgpu(&next_canvas)
                    .await
                    .map_err(|e| JsValue::from_str(&e))?;
                let options = web_options_existing(existing);
                let runner = eframe::WebRunner::new();
                let shared_for_app = shared_c.clone();
                let entry_for_app = entry_c.clone();
                let h_for_app = h_id.clone();
                {
                    let mut e = entry_c.borrow_mut();
                    e.canvas = next_canvas.clone();
                    e.parked = false;
                    e.disposed = false;
                    e.runner = runner.clone();
                }
                runner
                    .start(
                        next_canvas.clone(),
                        options,
                        Box::new(move |cc| {
                            entry_for_app.borrow_mut().egui_ctx = Some(cc.egui_ctx.clone());
                            Ok(Box::new(LightSliceApp {
                                handle_id: h_for_app,
                                shared: shared_for_app,
                                entry: entry_for_app,
                                fonts_ready_local: false,
                            }))
                        }),
                    )
                    .await?;
                REGISTRY.with(|r| {
                    r.borrow_mut().resume(&h_id);
                });
                sync_handle_state(&handle_c, "mounted");
                host_bridge::emit_lifecycle(
                    &next_canvas,
                    "resumed",
                    &json!({ "handleId": h_id }),
                );
                Ok(JsValue::UNDEFINED)
            })
        });
        let _ = js_sys::Reflect::set(&handle, &"resume".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // resize(widthPx, heightPx, devicePixelRatio?)
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue, JsValue)>::new(move |w: JsValue, h: JsValue, dpr: JsValue| {
            let width = w.as_f64().unwrap_or(0.0).max(1.0) as f32;
            let height = h.as_f64().unwrap_or(0.0).max(1.0) as f32;
            let pixel_ratio = dpr.as_f64().unwrap_or(1.0).max(0.5) as f32;
            REGISTRY.with(|r| {
                r.borrow_mut().resize(&h_id, width, height, pixel_ratio);
            });
            let mut e = entry_c.borrow_mut();
            e.input_map.width_px = width;
            e.input_map.height_px = height;
            e.input_map.dpr = pixel_ratio;
            e.canvas.set_width((width * pixel_ratio).round() as u32);
            e.canvas.set_height((height * pixel_ratio).round() as u32);
            if let Some(sctx) = &e.egui_ctx {
                sctx.request_repaint();
            }
        });
        let _ = js_sys::Reflect::set(&handle, &"resize".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // setPanelSlice(slice)
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let cb = Closure::<dyn FnMut(JsValue)>::new(move |slice_val: JsValue| {
            let raw = slice_val.as_string().unwrap_or_default();
            if let Some(slice) = PanelSlice::parse(&raw) {
                REGISTRY.with(|r| {
                    r.borrow_mut().set_panel_slice(&h_id, slice);
                });
                let mut e = entry_c.borrow_mut();
                e.panel_slice = slice;
                e.input_map.panel_slice = slice;
                let _ = e.canvas.set_attribute("data-panel-slice", slice.as_str());
                let _ = js_sys::Reflect::set(
                    &handle_c,
                    &"panelSlice".into(),
                    &slice.as_str().into(),
                );
                if let Some(sctx) = &e.egui_ctx {
                    sctx.request_repaint();
                }
            }
        });
        let _ = js_sys::Reflect::set(
            &handle,
            &"setPanelSlice".into(),
            cb.as_ref().unchecked_ref(),
        );
        cb.forget();
    }

    // execute(command, params?) -> Promise<any>
    {
        let shared_c = shared.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(
            move |cmd_val: JsValue, params_val: JsValue| {
                let cmd = cmd_val.as_string().unwrap_or_default();
                let params = host_bridge::from_js(&params_val);
                let bridge = shared_c.borrow().bridge.clone();
                host_bridge::enqueue_promise(
                    &bridge,
                    "engine.execute",
                    json!({ "command": cmd, "params": params }),
                )
            },
        );
        let _ = js_sys::Reflect::set(&handle, &"execute".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // rpc(method, params?) -> Promise<any>
    {
        let shared_c = shared.clone();
        let entry_c = entry.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(
            move |method_val: JsValue, params_val: JsValue| {
                let method = method_val.as_string().unwrap_or_default();
                let params = host_bridge::from_js(&params_val);
                match method.as_str() {
                    "selection.hitTest" => {
                        let slice = entry_c.borrow().panel_slice;
                        let query = host_bridge::parse_hit_test_box(&params, slice);
                        let st = shared_c.borrow();
                        let result = host_bridge::hit_test_app(&st.app, slice, &query);
                        let payload = json!({ "ok": true, "result": result });
                        wasm_bindgen_futures::future_to_promise(async move {
                            Ok(host_bridge::to_js_public(&payload))
                        })
                    }
                    "beforeStop.readbackReceipt" => {
                        let verb = params
                            .get("verb")
                            .and_then(Value::as_str)
                            .unwrap_or("check");
                        let st = shared_c.borrow();
                        let receipt = host_bridge::build_readback_receipt(&st.app, verb);
                        let payload = json!({ "ok": true, "result": receipt });
                        wasm_bindgen_futures::future_to_promise(async move {
                            Ok(host_bridge::to_js_public(&payload))
                        })
                    }
                    _ => {
                        let bridge = shared_c.borrow().bridge.clone();
                        host_bridge::enqueue_promise(&bridge, &method, params)
                    }
                }
            },
        );
        let _ = js_sys::Reflect::set(&handle, &"rpc".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // dispose() -> Promise<void>
    {
        let h_id = handle_id;
        let entry_c = entry;
        let handle_c = handle.clone();
        let shared_c = shared;
        let cb = Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            REGISTRY.with(|r| {
                r.borrow_mut().dispose(&h_id);
            });
            let canvas = {
                let mut e = entry_c.borrow_mut();
                e.disposed = true;
                e.parked = true;
                e.runner.destroy();
                e.canvas.clone()
            };
            {
                let mut st = shared_c.borrow_mut();
                if st.logic_owner_handle.as_deref() == Some(&h_id) {
                    st.logic_owner_handle = None;
                }
            }
            SLICES.with(|s| {
                s.borrow_mut().remove(&h_id);
            });
            sync_handle_state(&handle_c, "disposed");
            host_bridge::emit_lifecycle(&canvas, "disposed", &json!({ "handleId": h_id }));
            wasm_bindgen_futures::future_to_promise(async { Ok(JsValue::UNDEFINED) })
        });
        let _ = js_sys::Reflect::set(&handle, &"dispose".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    handle
}

pub async fn mount_with_options(
    canvas: HtmlCanvasElement,
    mut opts: MountOptions,
) -> Result<JsValue, JsValue> {
    opts.engine_id = host_bridge::ENGINE_ID.to_string();
    let rec = REGISTRY.with(|r| r.borrow_mut().mount(&opts));
    if rec.wgpu_mode != WgpuSetupMode::Existing {
        return Err(JsValue::from_str("only WgpuSetup::Existing is permitted"));
    }
    apply_canvas_attributes(&canvas, &rec);
    let existing = ensure_existing_wgpu(&canvas)
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let web_opts = web_options_existing(existing);
    let runner = eframe::WebRunner::new();

    let input_map = ViewportInputMap {
        viewport_id: opts.viewport_id.clone(),
        panel_slice: rec.panel_slice,
        width_px: canvas.client_width().max(1) as f32,
        height_px: canvas.client_height().max(1) as f32,
        dpr: opts.device_pixel_ratio.max(0.5),
        focused: true,
    };
    let entry = Rc::new(RefCell::new(SliceEntry {
        canvas: canvas.clone(),
        panel_slice: rec.panel_slice,
        embedded_chrome: rec.embedded_chrome,
        input_map,
        runner: runner.clone(),
        egui_ctx: None,
        parked: false,
        disposed: false,
    }));
    SLICES.with(|s| {
        s.borrow_mut().insert(rec.handle_id.clone(), entry.clone());
    });

    let shared_slot: Rc<RefCell<Option<Rc<RefCell<SharedLightState>>>>> =
        Rc::new(RefCell::new(None));
    let err_slot: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let shared_slot_c = shared_slot.clone();
    let err_slot_c = err_slot.clone();
    let entry_for_app = entry.clone();
    let canvas_for_app = canvas.clone();
    let opts_for_app = opts.clone();
    let h_id_for_app = rec.handle_id.clone();

    runner
        .start(
            canvas.clone(),
            web_opts,
            Box::new(move |cc| {
                entry_for_app.borrow_mut().egui_ctx = Some(cc.egui_ctx.clone());
                match build_primary_state(&cc.egui_ctx, &canvas_for_app, &opts_for_app) {
                    Ok(shared) => {
                        *shared_slot_c.borrow_mut() = Some(shared.clone());
                        Ok(Box::new(LightSliceApp {
                            handle_id: h_id_for_app,
                            shared,
                            entry: entry_for_app,
                            fonts_ready_local: false,
                        }))
                    }
                    Err(e) => {
                        *err_slot_c.borrow_mut() = Some(e.clone());
                        Err(e.into())
                    }
                }
            }),
        )
        .await?;

    if let Some(err) = err_slot.borrow().clone() {
        return Err(JsValue::from_str(&err));
    }
    let shared = shared_slot
        .borrow()
        .clone()
        .or_else(|| SHARED_STATE.with(|s| s.borrow().clone()))
        .ok_or_else(|| JsValue::from_str("failed to initialize shared LightcraftApp state"))?;
    Ok(build_mount_handle(&rec, shared, entry).into())
}

#[wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    let parsed = normalize_mount_options(&opts);
    wasm_bindgen_futures::future_to_promise(async move {
        mount_with_options(canvas, parsed).await
    })
}
