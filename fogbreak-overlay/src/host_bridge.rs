//! Host bridge for Fogbreak Light (`fogbreak-light`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};

use base64::Engine as Base64Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, PanelSlice, ReadbackVerifiedReceipt,
};
use lightcraft_develop::{Mask, MaskShape};
use lightcraft_engine::export::{ExportFormat, ExportOptions, export_photo};
use lightcraft_geom::Point;
use lightcraft_raster::Rgba8;
use lightcraft_ui_egui::{LightcraftApp, control};
use lightcraft_web::store::{Originals, content_hash};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

pub const ENGINE_ID: &str = "fogbreak-light";
pub const DEFAULT_HOST_KEY: &str = "fogbreakLightHost";
pub const CANVAS_ID: &str = "fogbreak_canvas";

struct PendingRpc {
    method: String,
    params: Value,
    resolve: js_sys::Function,
    reject: js_sys::Function,
}

struct WaitingControl {
    rx: Receiver<Value>,
    resolve: js_sys::Function,
    reject: js_sys::Function,
}

enum SyncAction {
    OpenBytes { name: String, bytes: Vec<u8> },
    SetTheme { dark: bool },
}

pub struct HostBridge {
    pub rpc_key: String,
    pub dark: bool,
    pub commands: Vec<Value>,
    originals: Originals,
    ctrl_tx: Sender<control::ControlRequest>,
    pending_rpcs: VecDeque<PendingRpc>,
    waiting_ctrl: Vec<WaitingControl>,
    pending_sync: VecDeque<SyncAction>,
    egui_ctx: Option<egui::Context>,
    active_canvas: Option<web_sys::HtmlCanvasElement>,
    no_arg_ret: Vec<Closure<dyn FnMut() -> JsValue>>,
    one_arg_ret: Vec<Closure<dyn FnMut(JsValue) -> JsValue>>,
    one_arg_promise: Vec<Closure<dyn FnMut(JsValue) -> js_sys::Promise>>,
    two_arg_ret: Vec<Closure<dyn FnMut(JsValue, JsValue) -> JsValue>>,
    two_arg_promise: Vec<Closure<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>>,
}

pub type SharedBridge = Rc<RefCell<HostBridge>>;

pub fn new_shared(
    originals: Originals,
    ctrl_tx: Sender<control::ControlRequest>,
    dark: bool,
) -> SharedBridge {
    let rpc_key = detect_rpc_key();
    Rc::new(RefCell::new(HostBridge {
        rpc_key,
        dark,
        commands: Vec::new(),
        originals,
        ctrl_tx,
        pending_rpcs: VecDeque::new(),
        waiting_ctrl: Vec::new(),
        pending_sync: VecDeque::new(),
        egui_ctx: None,
        active_canvas: None,
        no_arg_ret: Vec::new(),
        one_arg_ret: Vec::new(),
        one_arg_promise: Vec::new(),
        two_arg_ret: Vec::new(),
        two_arg_promise: Vec::new(),
    }))
}

pub fn attach_canvas(bridge: &SharedBridge, canvas: &web_sys::HtmlCanvasElement) {
    let mut b = bridge.borrow_mut();
    if let Some(key) = canvas.get_attribute("data-rpc-key") {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            b.rpc_key = trimmed.to_string();
        }
    }
    b.active_canvas = Some(canvas.clone());
}

pub fn attach_ctx(bridge: &SharedBridge, ctx: &egui::Context, app: &LightcraftApp) {
    let mut b = bridge.borrow_mut();
    b.egui_ctx = Some(ctx.clone());
    refresh_commands_inner(&mut b, app);
}

pub fn refresh_commands(bridge: &SharedBridge, app: &LightcraftApp) {
    let mut b = bridge.borrow_mut();
    refresh_commands_inner(&mut b, app);
}

fn refresh_commands_inner(b: &mut HostBridge, app: &LightcraftApp) {
    if let Value::Array(items) = control::all_commands(app) {
        b.commands = items;
    }
}

pub fn find_canvas(doc: &web_sys::Document) -> Option<web_sys::HtmlCanvasElement> {
    doc.query_selector("canvas[data-host=\"page\"][data-engine=\"fogbreak-light\"]")
        .ok()
        .flatten()
        .or_else(|| doc.get_element_by_id(CANVAS_ID))
        .and_then(|el| el.dyn_into::<web_sys::HtmlCanvasElement>().ok())
}

pub fn detect_rpc_key() -> String {
    let fallback = DEFAULT_HOST_KEY.to_string();
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return fallback;
    };
    if let Some(el) = find_canvas(&doc)
        && let Some(key) = el.get_attribute("data-rpc-key")
    {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    fallback
}

pub fn install(bridge: &SharedBridge) -> Result<js_sys::Object, String> {
    let win = web_sys::window().ok_or_else(|| "window missing".to_string())?;
    let host_obj = js_sys::Object::new();

    set_prop(&host_obj, "engine", &JsValue::from_str(ENGINE_ID))?;
    set_prop(&host_obj, "rpcKey", &JsValue::from_str(&bridge.borrow().rpc_key))?;

    install_command_methods(bridge, &host_obj)?;
    install_async_methods(bridge, &host_obj)?;
    install_lifecycle_methods(bridge, &host_obj)?;
    install_theme_and_io(bridge, &host_obj)?;

    let key = bridge.borrow().rpc_key.clone();
    set_prop(&win, &key, &host_obj)?;
    Ok(host_obj)
}

fn install_command_methods(
    bridge: &SharedBridge,
    host_obj: &js_sys::Object,
) -> Result<(), String> {
    let b1 = Rc::clone(bridge);
    let commands_fn = Closure::wrap(Box::new(move || {
        to_js(&Value::Array(b1.borrow().commands.clone()))
    }) as Box<dyn FnMut() -> JsValue>);
    set_prop(host_obj, "commands", commands_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().no_arg_ret.push(commands_fn);

    let b2 = Rc::clone(bridge);
    let list_fn = Closure::wrap(Box::new(move |query: JsValue| {
        let q = query.as_string().unwrap_or_default();
        to_js(&filter_commands(&b2.borrow().commands, &q))
    }) as Box<dyn FnMut(JsValue) -> JsValue>);
    set_prop(host_obj, "listCommands", list_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().one_arg_ret.push(list_fn);

    let b3 = Rc::clone(bridge);
    let desc_fn = Closure::wrap(Box::new(move |id: JsValue| {
        let wanted = id.as_string().unwrap_or_default();
        let val = find_command(&b3.borrow().commands, &wanted).unwrap_or(Value::Null);
        to_js(&val)
    }) as Box<dyn FnMut(JsValue) -> JsValue>);
    set_prop(
        host_obj,
        "describeCommand",
        desc_fn.as_ref().unchecked_ref(),
    )?;
    bridge.borrow_mut().one_arg_ret.push(desc_fn);
    Ok(())
}

fn install_async_methods(
    bridge: &SharedBridge,
    host_obj: &js_sys::Object,
) -> Result<(), String> {
    register_two_arg_promise(bridge, host_obj, "execute", |method_js, params_js| {
        let cmd = method_js.as_string().unwrap_or_default();
        let params = from_js(&params_js);
        (
            "engine.execute".to_string(),
            json!({ "command": cmd, "params": params }),
        )
    })?;
    register_two_arg_promise(bridge, host_obj, "executeCommand", |method_js, params_js| {
        let cmd = method_js.as_string().unwrap_or_default();
        let params = from_js(&params_js);
        (
            "engine.execute".to_string(),
            json!({ "command": cmd, "params": params }),
        )
    })?;
    register_two_arg_promise(bridge, host_obj, "request", |method_js, params_js| {
        let method = method_js.as_string().unwrap_or_default();
        let params = from_js(&params_js);
        (method, params)
    })?;

    for (js_name, rpc_name) in [
        ("docInspect", "document.inspect"),
        ("uiInspect", "ui.inspect"),
        ("inspect", "fogbreak.inspect"),
        ("screenshot", "fogbreak.screenshot"),
    ] {
        let b = Rc::clone(bridge);
        let rpc = rpc_name.to_string();
        let cb = Closure::wrap(Box::new(move |params_js: JsValue| {
            enqueue_promise(&b, &rpc, from_js(&params_js))
        }) as Box<dyn FnMut(JsValue) -> js_sys::Promise>);
        set_prop(host_obj, js_name, cb.as_ref().unchecked_ref())?;
        bridge.borrow_mut().one_arg_promise.push(cb);
    }
    Ok(())
}

fn install_lifecycle_methods(
    bridge: &SharedBridge,
    host_obj: &js_sys::Object,
) -> Result<(), String> {
    let b_open = Rc::clone(bridge);
    let open_fn = Closure::wrap(Box::new(move |name_js: JsValue, bytes_js: JsValue| {
        let name = name_js
            .as_string()
            .unwrap_or_else(|| "photo.png".to_string());
        match decode_bytes(&bytes_js) {
            Ok(bytes) => {
                let len = bytes.len();
                let mut guard = b_open.borrow_mut();
                guard.pending_sync.push_back(SyncAction::OpenBytes {
                    name: name.clone(),
                    bytes,
                });
                if let Some(ctx) = &guard.egui_ctx {
                    ctx.request_repaint();
                }
                drop(guard);
                emit_open(&name, len);
                to_js(&json!({ "ok": true, "name": name, "bytes": len }))
            }
            Err(err) => to_js(&json!({ "ok": false, "error": err })),
        }
    }) as Box<dyn FnMut(JsValue, JsValue) -> JsValue>);
    set_prop(host_obj, "open", open_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().two_arg_ret.push(open_fn);

    let handoff_fn = Closure::wrap(Box::new(move |target_js: JsValue, payload_js: JsValue| {
        let target = target_js.as_string().unwrap_or_default();
        let payload = from_js(&payload_js);
        emit_handoff(&target, &payload);
        to_js(&json!({ "ok": true, "target": target }))
    }) as Box<dyn FnMut(JsValue, JsValue) -> JsValue>);
    set_prop(
        host_obj,
        "emitHandoff",
        handoff_fn.as_ref().unchecked_ref(),
    )?;
    bridge.borrow_mut().two_arg_ret.push(handoff_fn);

    let b_theme = Rc::clone(bridge);
    let theme_fn = Closure::wrap(Box::new(move |mode_js: JsValue| {
        let dark = set_theme_sync(&b_theme, mode_js.as_string().as_deref());
        to_js(&json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
    }) as Box<dyn FnMut(JsValue) -> JsValue>);
    set_prop(host_obj, "setTheme", theme_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().one_arg_ret.push(theme_fn);
    Ok(())
}

fn install_theme_and_io(
    bridge: &SharedBridge,
    host_obj: &js_sys::Object,
) -> Result<(), String> {
    let theme_obj = js_sys::Object::new();
    let bt1 = Rc::clone(bridge);
    let theme_get = Closure::wrap(Box::new(move || {
        let dark = bt1.borrow().dark;
        to_js(&json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
    }) as Box<dyn FnMut() -> JsValue>);
    set_prop(&theme_obj, "get", theme_get.as_ref().unchecked_ref())?;
    bridge.borrow_mut().no_arg_ret.push(theme_get);

    let bt2 = Rc::clone(bridge);
    let theme_set = Closure::wrap(Box::new(move |mode_js: JsValue| {
        let dark = set_theme_sync(&bt2, mode_js.as_string().as_deref());
        to_js(&json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
    }) as Box<dyn FnMut(JsValue) -> JsValue>);
    set_prop(&theme_obj, "set", theme_set.as_ref().unchecked_ref())?;
    bridge.borrow_mut().one_arg_ret.push(theme_set);
    set_prop(host_obj, "theme", &theme_obj)?;

    let io_obj = js_sys::Object::new();
    let formats_fn =
        Closure::wrap(Box::new(move || to_js(&io_formats_value())) as Box<dyn FnMut() -> JsValue>);
    set_prop(&io_obj, "formats", formats_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().no_arg_ret.push(formats_fn);

    register_two_arg_promise(bridge, &io_obj, "import", |name_js, bytes_js| {
        let name = name_js
            .as_string()
            .unwrap_or_else(|| "photo.png".to_string());
        match decode_bytes(&bytes_js) {
            Ok(bytes) => (
                "io.import".to_string(),
                json!({ "name": name, "base64": BASE64.encode(bytes) }),
            ),
            Err(err) => ("io.importError".to_string(), json!({ "error": err })),
        }
    })?;

    let b_exp = Rc::clone(bridge);
    let export_fn = Closure::wrap(Box::new(move |opts_js: JsValue| {
        enqueue_promise(&b_exp, "io.export", from_js(&opts_js))
    }) as Box<dyn FnMut(JsValue) -> js_sys::Promise>);
    set_prop(&io_obj, "export", export_fn.as_ref().unchecked_ref())?;
    bridge.borrow_mut().one_arg_promise.push(export_fn);

    set_prop(host_obj, "io", &io_obj)?;
    Ok(())
}

fn set_theme_sync(bridge: &SharedBridge, mode: Option<&str>) -> bool {
    let current = bridge.borrow().dark;
    let dark = match mode.map(str::trim) {
        Some(m) if m.eq_ignore_ascii_case("dark") => true,
        Some(m) if m.eq_ignore_ascii_case("light") => false,
        Some(m) if m.eq_ignore_ascii_case("toggle") || m.is_empty() => !current,
        _ => current,
    };
    {
        let mut guard = bridge.borrow_mut();
        guard.dark = dark;
        guard.pending_sync.push_back(SyncAction::SetTheme { dark });
        if let Some(ctx) = &guard.egui_ctx {
            ctx.request_repaint();
        }
    }
    crate::theme::sync_document_theme(dark);
    emit_theme(dark);
    dark
}

pub fn enqueue_promise(bridge: &SharedBridge, method: &str, params: Value) -> js_sys::Promise {
    let b = Rc::clone(bridge);
    let m = method.to_string();
    js_sys::Promise::new(&mut |resolve, reject| {
        let mut guard = b.borrow_mut();
        guard.pending_rpcs.push_back(PendingRpc {
            method: m.clone(),
            params: params.clone(),
            resolve,
            reject,
        });
        if let Some(ctx) = &guard.egui_ctx {
            ctx.request_repaint();
        }
    })
}

fn register_two_arg_promise<F>(
    bridge: &SharedBridge,
    target: &js_sys::Object,
    prop: &str,
    map_args: F,
) -> Result<(), String>
where
    F: Fn(JsValue, JsValue) -> (String, Value) + 'static,
{
    let b = Rc::clone(bridge);
    let cb = Closure::wrap(Box::new(move |a: JsValue, c: JsValue| {
        let (method, params) = map_args(a, c);
        enqueue_promise(&b, &method, params)
    }) as Box<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>);
    set_prop(target, prop, cb.as_ref().unchecked_ref())?;
    bridge.borrow_mut().two_arg_promise.push(cb);
    Ok(())
}

/// Apply pending sync updates and forward async bridge requests before `LightcraftApp::logic`.
pub fn prepare_frame(
    bridge: &SharedBridge,
    app: &mut LightcraftApp,
    ctx: &egui::Context,
) -> bool {
    let (sync_actions, rpcs) = {
        let mut guard = bridge.borrow_mut();
        guard.egui_ctx = Some(ctx.clone());
        let syncs: Vec<_> = guard.pending_sync.drain(..).collect();
        let rpcs: Vec<_> = guard.pending_rpcs.drain(..).collect();
        (syncs, rpcs)
    };
    let mut theme_override = None;
    for action in sync_actions {
        match action {
            SyncAction::OpenBytes { name, bytes } => {
                let _ = import_photo_bytes(&bridge.borrow().originals, app, &name, bytes);
            }
            SyncAction::SetTheme { dark } => {
                apply_theme_to_app(app, ctx, dark);
                theme_override = Some(dark);
            }
        }
    }
    for rpc in rpcs {
        handle_rpc(bridge, app, ctx, rpc);
    }
    theme_override.unwrap_or_else(|| app.ui.settings.theme(app.system_theme(ctx)).is_dark())
}

/// Poll async control replies and refresh command list after `LightcraftApp::logic`.
pub fn finish_frame(bridge: &SharedBridge, app: &LightcraftApp) {
    let mut waiting = {
        let mut guard = bridge.borrow_mut();
        std::mem::take(&mut guard.waiting_ctrl)
    };
    waiting.retain(|item| match item.rx.try_recv() {
        Ok(val) => {
            if val.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("control call failed");
                let _ = item.reject.call1(&JsValue::NULL, &JsValue::from_str(err));
            } else {
                let payload = val.get("result").cloned().unwrap_or(val);
                let _ = item.resolve.call1(&JsValue::NULL, &to_js(&payload));
            }
            false
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => true,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            let _ = item
                .reject
                .call1(&JsValue::NULL, &JsValue::from_str("control channel closed"));
            false
        }
    });
    let mut guard = bridge.borrow_mut();
    guard.waiting_ctrl.extend(waiting);
    refresh_commands_inner(&mut guard, app);
}

fn apply_theme_to_app(app: &mut LightcraftApp, ctx: &egui::Context, dark: bool) {
    let theme_id = if dark { "midnight" } else { "paper" };
    let _ = app.run("view.theme", json!({ "theme": theme_id }));
    crate::theme::sync_document_theme(dark);
    crate::theme::apply_palette(ctx, dark);
    ctx.request_repaint();
}

fn handle_rpc(
    bridge: &SharedBridge,
    app: &mut LightcraftApp,
    ctx: &egui::Context,
    rpc: PendingRpc,
) {
    let method = rpc.method.as_str();
    let params = rpc.params;
    let resolve = rpc.resolve;
    let reject = rpc.reject;

    if should_forward_to_control(method) {
        let (req, rx) = control::ControlRequest::new(method, params);
        let tx = bridge.borrow().ctrl_tx.clone();
        if tx.send(req).is_ok() {
            bridge.borrow_mut().waiting_ctrl.push(WaitingControl {
                rx,
                resolve,
                reject,
            });
            ctx.request_repaint();
        } else {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("control channel unavailable"),
            );
        }
        return;
    }

    let result = dispatch_sync(bridge, app, ctx, method, params);
    match result {
        Ok(val) => {
            let _ = resolve.call1(&JsValue::NULL, &to_js(&val));
        }
        Err(msg) => {
            let _ = reject.call1(&JsValue::NULL, &JsValue::from_str(&msg));
        }
    }
}

fn should_forward_to_control(method: &str) -> bool {
    matches!(method, "ui.menu.list" | "ui.menu.tree" | "ui.widgets")
        || method.starts_with("ui.click")
        || method.starts_with("ui.drag")
        || method.starts_with("ui.hover")
        || method.starts_with("ui.move")
        || method.starts_with("ui.pointer")
        || method.starts_with("ui.key")
        || method.starts_with("ui.text")
        || method.starts_with("ui.clipboard")
        || method.starts_with("ui.scroll")
        || method.starts_with("ui.zoom")
        || method.starts_with("ui.dialog")
        || method.starts_with("ui.set")
        || method.starts_with("ui.dropFiles")
        || method.starts_with("ui.resize")
}

fn dispatch_sync(
    bridge: &SharedBridge,
    app: &mut LightcraftApp,
    ctx: &egui::Context,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    match method {
        "commands.list" | "engine.commands" | "command.list" => Ok(Value::Array(
            control::all_commands(app).as_array().cloned().unwrap_or_default(),
        )),
        "commands.describe" | "command.describe" => {
            let id = params
                .get("id")
                .or_else(|| params.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(find_command(&bridge.borrow().commands, id).unwrap_or(Value::Null))
        }
        "theme.get" => {
            let dark = app.ui.settings.theme(app.system_theme(ctx)).is_dark();
            Ok(json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
        }
        "theme.set" => {
            let mode = params
                .get("theme")
                .or_else(|| params.get("mode"))
                .and_then(Value::as_str);
            let dark = set_theme_sync(bridge, mode);
            apply_theme_to_app(app, ctx, dark);
            Ok(json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
        }
        "io.formats" => Ok(io_formats_value()),
        "io.importError" => Err(params
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("invalid byte payload")
            .to_string()),
        "io.import" => handle_io_import(bridge, app, &params),
        "io.export" => handle_io_export(app, &params),
        "selection.hitTest" => {
            let query = parse_hit_test_box(&params, PanelSlice::Full);
            let result = hit_test_app(app, query.panel_slice.unwrap_or(PanelSlice::Full), &query);
            serde_json::to_value(result).map_err(|e| e.to_string())
        }
        "beforeStop.readbackReceipt" => {
            let verb = params
                .get("verb")
                .and_then(Value::as_str)
                .unwrap_or("check");
            let receipt = build_readback_receipt(app, verb);
            serde_json::to_value(receipt).map_err(|e| e.to_string())
        }
        "handoff.emit" => {
            let target = params.get("target").and_then(Value::as_str).unwrap_or("");
            let payload = params.get("payload").cloned().unwrap_or(Value::Null);
            emit_handoff(target, &payload);
            Ok(json!({ "ok": true, "target": target }))
        }
        "document.inspect" => inspect_catalog_or_photo(app, &params),
        "ui.inspect" => Ok(control::inspect(app, ctx)),
        "fogbreak.inspect" => Ok(json!({
            "engine": ENGINE_ID,
            "document": inspect_catalog_or_photo(app, &json!({})).ok(),
            "ui": control::inspect(app, ctx),
        })),
        "fogbreak.screenshot" | "ui.screenshot" => {
            let canvas = bridge.borrow().active_canvas.clone();
            capture_canvas_png(canvas.as_ref())
        }
        "engine.execute" | "command" => {
            let id = params
                .get("command")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .ok_or("missing `command`")?;
            let args = params
                .get("params")
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| json!({}));
            let res = app.run(id, args)?;
            ctx.request_repaint();
            Ok(res)
        }
        other => {
            let args = if params.is_null() { json!({}) } else { params };
            let res = app.run(other, args)?;
            ctx.request_repaint();
            Ok(res)
        }
    }
}

fn inspect_catalog_or_photo(app: &mut LightcraftApp, params: &Value) -> Result<Value, String> {
    if app.session.active().is_some() || params.get("id").is_some() {
        let mut out = app.run("photo.inspect", params.clone())?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("photoCount".into(), json!(app.session.catalog.len()));
            if let Ok(state) = app.run("library.state", json!({})) {
                obj.insert("library".into(), state);
            }
        }
        return Ok(out);
    }
    let state = app.run("library.state", json!({})).unwrap_or_else(|_| json!({}));
    Ok(json!({
        "photoCount": app.session.catalog.len(),
        "active": null,
        "library": state,
    }))
}

fn decode_bytes_from_json(params: &Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = params.get("base64").and_then(Value::as_str) {
        return BASE64
            .decode(b64.trim())
            .map_err(|e| format!("invalid base64: {e}"));
    }
    let raw = params.get("bytes").or_else(|| params.get("data"));
    if let Some(Value::String(b64)) = raw {
        return BASE64
            .decode(b64.trim())
            .map_err(|e| format!("invalid base64: {e}"));
    }
    if let Some(Value::Array(arr)) = raw {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let n = item.as_u64().ok_or("byte array element must be numeric")?;
            out.push(n.min(255) as u8);
        }
        return Ok(out);
    }
    Err("missing `base64`, `bytes`, or `data`".to_string())
}

fn handle_io_import(
    bridge: &SharedBridge,
    app: &mut LightcraftApp,
    params: &Value,
) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("photo.png");
    let bytes = decode_bytes_from_json(params)?;
    let len = bytes.len();
    let result = import_photo_bytes(&bridge.borrow().originals, app, name, bytes)?;
    emit_open(name, len);
    Ok(json!({ "ok": true, "name": name, "bytes": len, "result": result }))
}

fn import_photo_bytes(
    originals: &Originals,
    app: &mut LightcraftApp,
    name: &str,
    bytes: Vec<u8>,
) -> Result<Value, String> {
    let hash = content_hash(&bytes);
    let path = originals.added(name, &hash, Arc::from(bytes));
    let imported = app.run("library.import", json!({ "paths": [path] }))?;
    if let Some(id) = imported
        .get("imported")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_u64)
    {
        let _ = app.run("library.select", json!({ "ids": [id] }));
    }
    Ok(imported)
}

fn handle_io_export(app: &mut LightcraftApp, params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_u64)
        .map(lightcraft_catalog::PhotoId)
        .or_else(|| app.session.active())
        .ok_or("no active or selected photo to export")?;
    let fmt_str = params
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("jpeg");
    let fmt = ExportFormat::parse(fmt_str)
        .ok_or_else(|| format!("unsupported export format `{fmt_str}`"))?;
    let mut opts = ExportOptions {
        format: fmt,
        ..ExportOptions::default()
    };
    if let Some(q) = params.get("quality").and_then(Value::as_u64) {
        opts.quality = q.clamp(1, 100) as u8;
    }
    if let Some(hdr) = params.get("hdr").and_then(Value::as_bool) {
        opts.hdr = hdr;
    }
    let exported = export_photo(&mut app.session, id, &opts, 1)?;
    let mime = lightcraft_web::store::mime_for(&exported.file_name);
    let b64 = BASE64.encode(&exported.bytes);
    emit_save(&exported.file_name, Some(fmt_str), &exported.bytes);
    Ok(json!({
        "name": exported.file_name,
        "format": fmt_str,
        "mimeType": mime,
        "width": exported.width,
        "height": exported.height,
        "bytes": exported.bytes.len(),
        "base64": b64,
    }))
}

pub fn encode_png_rgba(img: &Rgba8) -> Vec<u8> {
    lightcraft_codecs::encode_png(
        &lightcraft_codecs::EncodeImage::rgba8(img),
        &lightcraft_codecs::EncodeMeta::default(),
    )
    .unwrap_or_default()
}

fn capture_canvas_png(canvas_opt: Option<&web_sys::HtmlCanvasElement>) -> Result<Value, String> {
    let canvas = match canvas_opt {
        Some(c) => c.clone(),
        None => {
            let doc = web_sys::window()
                .and_then(|w| w.document())
                .ok_or("document unavailable")?;
            find_canvas(&doc).ok_or("canvas element not found")?
        }
    };
    let url = canvas
        .to_data_url_with_type("image/png")
        .map_err(|_| "canvas capture failed".to_string())?;
    Ok(json!({
        "dataUrl": url,
        "mimeType": "image/png",
        "width": canvas.width(),
        "height": canvas.height(),
    }))
}

fn io_formats_value() -> Value {
    json!({
        "import": ["jpg", "jpeg", "png", "tif", "tiff", "webp", "avif", "jxl", "heic", "heif", "dng", "cr2", "cr3", "nef", "arw", "raf", "orf", "rw2", "pef", "srw", "psd", "gif"],
        "export": ["jpeg", "jpg", "png", "tiff", "tif", "psd", "webp", "avif", "jxl", "original", "dng", "rendereddng"],
    })
}

fn filter_commands(commands: &[Value], query: &str) -> Value {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Value::Array(commands.to_vec());
    }
    let filtered: Vec<Value> = commands
        .iter()
        .filter(|entry| {
            ["id", "label", "shortcut"].iter().any(|field| {
                entry
                    .get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.to_ascii_lowercase().contains(&needle))
            })
        })
        .cloned()
        .collect();
    Value::Array(filtered)
}

fn find_command(commands: &[Value], wanted: &str) -> Option<Value> {
    let w = wanted.trim();
    if w.is_empty() {
        return None;
    }
    commands
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(w))
        .cloned()
}

fn decode_bytes(val: &JsValue) -> Result<Vec<u8>, String> {
    if let Some(s) = val.as_string() {
        return BASE64
            .decode(s.trim())
            .map_err(|e| format!("invalid base64: {e}"));
    }
    if val.is_instance_of::<js_sys::Uint8Array>() || val.is_instance_of::<js_sys::ArrayBuffer>() {
        return Ok(js_sys::Uint8Array::new(val).to_vec());
    }
    if js_sys::Array::is_array(val) {
        let arr = js_sys::Array::from(val);
        let mut out = Vec::with_capacity(arr.length() as usize);
        for item in arr.iter() {
            let n = item
                .as_f64()
                .ok_or("byte array element must be numeric")?;
            out.push((n as i64).clamp(0, 255) as u8);
        }
        return Ok(out);
    }
    Err("expected Uint8Array, ArrayBuffer, number[], or base64 string".to_string())
}

pub fn emit_ready(rpc_key: &str, command_count: usize) {
    emit_event(
        "ready",
        &json!({
            "engine": ENGINE_ID,
            "rpcKey": rpc_key,
            "commandCount": command_count,
            "version": env!("CARGO_PKG_VERSION"),
            "capabilities": {
                "multiMount": true,
                "hitTest": true,
                "readbackReceipt": true,
                "io": true,
            }
        }),
    );
}

pub fn emit_failed(error: &str) {
    emit_event("failed", &json!({ "engine": ENGINE_ID, "error": error }));
}

pub fn emit_dirty(dirty: bool, active_id: Option<u64>, title: Option<&str>) {
    emit_event(
        "dirty",
        &json!({
            "engine": ENGINE_ID,
            "dirty": dirty,
            "activePhoto": active_id,
            "title": title,
        }),
    );
}

pub fn emit_save(name: &str, format: Option<&str>, bytes: &[u8]) {
    emit_event(
        "save",
        &json!({
            "engine": ENGINE_ID,
            "name": name,
            "format": format,
            "bytes": bytes.len(),
            "base64": BASE64.encode(bytes),
        }),
    );
}

pub fn emit_open(name: &str, byte_count: usize) {
    emit_event(
        "open",
        &json!({ "engine": ENGINE_ID, "name": name, "bytes": byte_count }),
    );
}

pub fn emit_handoff(target: &str, payload: &Value) {
    emit_event(
        "handoff",
        &json!({ "engine": ENGINE_ID, "target": target, "payload": payload }),
    );
}

pub fn emit_theme(dark: bool) {
    emit_event(
        "theme",
        &json!({
            "engine": ENGINE_ID,
            "theme": if dark { "dark" } else { "light" },
            "dark": dark,
        }),
    );
}

pub fn emit_lifecycle(canvas: &web_sys::HtmlCanvasElement, suffix: &str, detail: &Value) {
    let name = format!("{ENGINE_ID}:{suffix}");
    let init = web_sys::CustomEventInit::new();
    init.set_bubbles(true);
    init.set_detail(&to_js(detail));
    if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(&name, &init) {
        let _ = canvas.dispatch_event(&ev);
    }
}

fn emit_event(suffix: &str, detail: &Value) {
    let Some(win) = web_sys::window() else {
        return;
    };
    let name = format!("{ENGINE_ID}:{suffix}");
    let init = web_sys::CustomEventInit::new();
    init.set_bubbles(true);
    init.set_detail(&to_js(detail));
    let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(&name, &init) else {
        return;
    };
    let _ = win.dispatch_event(&ev);
    if let Some(canvas) = win.document().and_then(|d| find_canvas(&d)) {
        let _ = canvas.dispatch_event(&ev);
    }
}

fn to_js(val: &Value) -> JsValue {
    let s = serde_json::to_string(val).unwrap_or_else(|_| "null".to_string());
    js_sys::JSON::parse(&s).unwrap_or(JsValue::NULL)
}

pub fn from_js(val: &JsValue) -> Value {
    if val.is_null() || val.is_undefined() {
        return Value::Null;
    }
    let Ok(s) = js_sys::JSON::stringify(val) else {
        return Value::Null;
    };
    s.as_string()
        .and_then(|txt| serde_json::from_str::<Value>(&txt).ok())
        .unwrap_or(Value::Null)
}

pub fn to_js_public(val: &Value) -> JsValue {
    to_js(val)
}

fn set_prop(target: &JsValue, key: &str, val: &JsValue) -> Result<(), String> {
    js_sys::Reflect::set(target, &JsValue::from_str(key), val)
        .map(|_| ())
        .map_err(|_| format!("failed to set host property `{key}`"))
}

pub fn parse_hit_test_box(params: &Value, default_slice: PanelSlice) -> HitTestBox {
    let box_obj = params.get("bbox").unwrap_or(params);
    let x = box_obj
        .get("x")
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let y = box_obj
        .get("y")
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let width = box_obj
        .get("width")
        .or_else(|| box_obj.get("w"))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let height = box_obj
        .get("height")
        .or_else(|| box_obj.get("h"))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let viewport_id = params
        .get("viewportId")
        .or_else(|| params.get("viewport_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let panel_slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .or(Some(default_slice));
    HitTestBox {
        x,
        y,
        width,
        height,
        viewport_id,
        panel_slice,
    }
}

fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2];
    let ay1 = a[1] + a[3];
    let bx1 = b[0] + b[2];
    let by1 = b[1] + b[3];
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

fn bbox_of_points(pts: &[Point]) -> Option<[f32; 4]> {
    let first = pts.first()?;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first.x, first.y, first.x, first.y);
    for p in pts.iter().skip(1) {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    let nx = min_x.clamp(0.0, 1.0) as f32;
    let ny = min_y.clamp(0.0, 1.0) as f32;
    let nw = (max_x - min_x).clamp(0.01, 1.0) as f32;
    let nh = (max_y - min_y).clamp(0.01, 1.0) as f32;
    Some([nx, ny, nw, nh])
}

fn mask_bounds_norm(mask: &Mask) -> [f32; 4] {
    let mut min_x = 1.0f32;
    let mut min_y = 1.0f32;
    let mut max_x = 0.0f32;
    let mut max_y = 0.0f32;
    let mut found = false;
    for comp in &mask.components {
        let b = match &comp.shape {
            MaskShape::Linear { start, end } => bbox_of_points(&[*start, *end]),
            MaskShape::Radial { center, rx, ry, .. } => {
                let x = (center.x - *rx).clamp(0.0, 1.0) as f32;
                let y = (center.y - *ry).clamp(0.0, 1.0) as f32;
                let w = (*rx * 2.0).clamp(0.01, 1.0) as f32;
                let h = (*ry * 2.0).clamp(0.01, 1.0) as f32;
                Some([x, y, w, h])
            }
            MaskShape::Brush { strokes } => {
                let pts: Vec<Point> = strokes
                    .iter()
                    .flat_map(|s| s.points.iter().copied())
                    .collect();
                bbox_of_points(&pts)
            }
            MaskShape::Object { hint, .. } => bbox_of_points(hint),
            _ => Some([0.0, 0.0, 1.0, 1.0]),
        };
        if let Some([x, y, w, h]) = b {
            found = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max((x + w).min(1.0));
            max_y = max_y.max((y + h).min(1.0));
        }
    }
    if !found {
        return [0.0, 0.0, 1.0, 1.0];
    }
    [
        min_x,
        min_y,
        (max_x - min_x).max(0.01),
        (max_y - min_y).max(0.01),
    ]
}

pub fn hit_test_app(
    app: &LightcraftApp,
    panel_slice: PanelSlice,
    query: &HitTestBox,
) -> HitTestResult {
    let bbox_norm = [query.x, query.y, query.width, query.height];
    let mut hits = Vec::new();
    if let Some(photo_id) = app.session.active()
        && let Some(photo) = app.session.catalog.photo(photo_id)
    {
        for mask in &photo.develop.masks {
            let norm = mask_bounds_norm(mask);
            if boxes_overlap(norm, bbox_norm) {
                hits.push(HitTarget {
                    node_id: format!("mask:{}", mask.id),
                    kind: "image_mask".to_string(),
                    label: mask.name.clone(),
                    bounds_norm: norm,
                    metadata: json!({
                        "photoId": photo_id.0,
                        "visible": mask.visible,
                        "invert": mask.invert,
                        "components": mask.components.len(),
                    }),
                });
            }
        }
        let region_norm = [0.0f32, 0.0f32, 1.0f32, 1.0f32];
        if boxes_overlap(region_norm, bbox_norm) {
            hits.push(HitTarget {
                node_id: format!("photo:{}", photo_id.0),
                kind: "image_region".to_string(),
                label: photo.file_name.clone(),
                bounds_norm: region_norm,
                metadata: json!({
                    "photoId": photo_id.0,
                    "width": photo.width,
                    "height": photo.height,
                    "format": photo.format,
                }),
            });
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: query.panel_slice.unwrap_or(panel_slice),
        bbox_norm,
        hits,
    }
}

pub fn build_readback_receipt(app: &LightcraftApp, verb: &str) -> ReadbackVerifiedReceipt {
    let mut failing = Vec::new();
    let mut revision = app.session.catalog.len() as u64;
    let mut digest_seed = format!("{ENGINE_ID}:{verb}:catalog={revision}");
    if let Some(id) = app.session.active() {
        match app.session.catalog.photo(id) {
            Some(photo) => {
                revision = revision.saturating_add(photo.history.len() as u64);
                if photo.develop.masks.iter().any(|m| m.name.trim().is_empty()) {
                    failing.push("unnamed_mask_invariant".to_string());
                }
                digest_seed.push_str(&format!(
                    ":photo={}:hist={}:masks={}",
                    id.0,
                    photo.history.len(),
                    photo.develop.masks.len()
                ));
            }
            None => failing.push("active_photo_missing".to_string()),
        }
    } else if matches!(verb, "edit" | "export" | "check") {
        failing.push("no_active_photo".to_string());
    }
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision,
        checksum_sha256: Some(sha256_hex(digest_seed.as_bytes())),
    }
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let b = i * 4;
            w[i] = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for (dst, add) in h.iter_mut().zip(vals) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{word:08x}");
    }
    out
}
