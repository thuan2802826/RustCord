//! Runtime Lua plugin loader for Rencord.
//!
//! Custom `.lua` plugins placed in the Rencord plugins folder are loaded via
//! `mlua` (Lua 5.4) and exposed as native `rencord::Plugin` implementations.

use crate::settings::{PluginSettings, SettingDef, SettingValue};
use crate::{ActionOutcome, ComposerButton, Cx, DeleteAction, MessageAction, Plugin, PluginMeta};
use discord::model::{Id, Message, OutgoingMessage};
use mlua::{Function, Lua, LuaSerdeExt, RegistryKey, Table, Value};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct LuaPlugin {
    lua: Lua,
    plugin_key: RegistryKey,
    meta: PluginMeta,
    settings: Vec<SettingDef>,
}

fn build_http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

fn install_rc_globals(lua: &Lua) -> mlua::Result<()> {
    let rc = lua.create_table()?;

    rc.set(
        "http_post",
        lua.create_function(|_, (url, body, headers): (String, String, Option<Table>)| {
            let client = build_http_client();
            let mut req = client.post(&url).body(body);
            let mut has_ct = false;
            if let Some(hdrs) = headers {
                for pair in hdrs.pairs::<String, String>() {
                    if let Ok((k, v)) = pair {
                        if k.eq_ignore_ascii_case("content-type") {
                            has_ct = true;
                        }
                        req = req.header(&k, &v);
                    }
                }
            }
            if !has_ct {
                req = req.header("Content-Type", "application/json");
            }
            match req.send() {
                Ok(resp) => {
                    let status = resp.status().as_u16() as i64;
                    let text = resp.text().unwrap_or_default();
                    Ok((status, text))
                }
                Err(e) => Ok((0i64, e.to_string())),
            }
        })?,
    )?;

    rc.set(
        "http_get",
        lua.create_function(|_, (url, headers): (String, Option<Table>)| {
            let client = build_http_client();
            let mut req = client.get(&url);
            if let Some(hdrs) = headers {
                for pair in hdrs.pairs::<String, String>() {
                    if let Ok((k, v)) = pair {
                        req = req.header(&k, &v);
                    }
                }
            }
            match req.send() {
                Ok(resp) => {
                    let status = resp.status().as_u16() as i64;
                    let text = resp.text().unwrap_or_default();
                    Ok((status, text))
                }
                Err(e) => Ok((0i64, e.to_string())),
            }
        })?,
    )?;

    rc.set(
        "json_encode",
        lua.create_function(|lua, val: Value| {
            let json: serde_json::Value = lua.from_value(val)?;
            serde_json::to_string(&json).map_err(mlua::Error::external)
        })?,
    )?;

    rc.set(
        "json_decode",
        lua.create_function(|lua, s: String| {
            let json: serde_json::Value = serde_json::from_str(&s).map_err(mlua::Error::external)?;
            lua.to_value(&json)
        })?,
    )?;

    rc.set(
        "log",
        lua.create_function(|_, msg: String| {
            log::info!("[Rencord Lua] {msg}");
            Ok(())
        })?,
    )?;

    lua.globals().set("rc", rc)?;
    lua.globals().set(
        "definePlugin",
        lua.create_function(|_, tbl: Table| Ok(tbl))?,
    )?;
    Ok(())
}

fn parse_meta(tbl: &Table, fallback_id: &str) -> mlua::Result<PluginMeta> {
    let id: String = tbl
        .get::<Option<String>>("id")?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_id.to_string());
    let name: String = tbl
        .get::<Option<String>>("name")?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.clone());
    let description: String = tbl
        .get::<Option<String>>("description")?
        .unwrap_or_default();
    let vencord_equivalent: Option<Cow<'static, str>> = tbl
        .get::<Option<String>>("vencord_equivalent")?
        .filter(|s| !s.is_empty())
        .map(Cow::Owned);
    let default_enabled: bool = tbl
        .get::<Option<bool>>("default_enabled")?
        .unwrap_or(true);

    let mut authors = Vec::new();
    if let Some(list) = tbl.get::<Option<Table>>("authors")? {
        for pair in list.sequence_values::<String>() {
            if let Ok(a) = pair {
                authors.push(Cow::Owned(a));
            }
        }
    }
    if authors.is_empty() {
        authors.push(Cow::Borrowed("Custom"));
    }

    Ok(PluginMeta {
        id: Cow::Owned(id),
        name: Cow::Owned(name),
        description: Cow::Owned(description),
        authors,
        vencord_equivalent,
        default_enabled,
    })
}

fn parse_settings(tbl: &Table) -> mlua::Result<Vec<SettingDef>> {
    let mut defs = Vec::new();
    let Some(list) = tbl.get::<Option<Table>>("settings")? else {
        return Ok(defs);
    };
    for entry in list.sequence_values::<Table>() {
        let item = match entry {
            Ok(t) => t,
            Err(_) => continue,
        };
        let key: String = match item.get("key") {
            Ok(k) => k,
            Err(_) => continue,
        };
        let kind: String = item
            .get::<Option<String>>("type")?
            .unwrap_or_else(|| "text".into());
        let label: String = item
            .get::<Option<String>>("label")?
            .unwrap_or_else(|| key.clone());
        let description: String = item
            .get::<Option<String>>("description")?
            .unwrap_or_default();

        match kind.as_str() {
            "bool" | "boolean" => {
                let default = item.get::<Option<bool>>("default")?.unwrap_or(false);
                defs.push(SettingDef::bool_dyn(key, label, description, default));
            }
            "number" => {
                let default = item.get::<Option<f64>>("default")?.unwrap_or(0.0);
                let min = item.get::<Option<f64>>("min")?.unwrap_or(0.0);
                let max = item.get::<Option<f64>>("max")?.unwrap_or(100.0);
                defs.push(SettingDef::number_dyn(key, label, description, default, min, max));
            }
            "select" => {
                let default = item.get::<Option<String>>("default")?.unwrap_or_default();
                let mut options = Vec::new();
                if let Some(opts) = item.get::<Option<Table>>("options")? {
                    for opt in opts.sequence_values::<Table>() {
                        if let Ok(pair) = opt {
                            let v: String = pair.get(1).unwrap_or_default();
                            let l: String = pair.get(2).unwrap_or_else(|_| v.clone());
                            options.push((v, l));
                        }
                    }
                }
                defs.push(SettingDef::select_dyn(key, label, description, default, options));
            }
            _ => {
                let default = item.get::<Option<String>>("default")?.unwrap_or_default();
                let placeholder = item.get::<Option<String>>("placeholder")?.unwrap_or_default();
                let multiline = item.get::<Option<bool>>("multiline")?.unwrap_or(false);
                defs.push(SettingDef::text_dyn(
                    key,
                    label,
                    description,
                    default,
                    placeholder,
                    multiline,
                ));
            }
        }
    }
    Ok(defs)
}

fn settings_to_lua(lua: &Lua, settings: &PluginSettings) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    for def in settings.defs() {
        match settings.get(def.key.as_ref()) {
            SettingValue::Bool(b) => tbl.set(def.key.as_ref(), b)?,
            SettingValue::Number(n) => tbl.set(def.key.as_ref(), n)?,
            SettingValue::Text(s) => tbl.set(def.key.as_ref(), s)?,
        }
    }
    Ok(tbl)
}

fn message_to_lua(lua: &Lua, msg: &Message) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set("id", msg.id.0.to_string())?;
    tbl.set("channel_id", msg.channel_id.0.to_string())?;
    tbl.set("guild_id", msg.guild_id.map(|g| g.0.to_string()))?;
    tbl.set("content", msg.content.clone())?;
    tbl.set("author_id", msg.author.id.0.to_string())?;
    tbl.set("author_name", msg.display_name().to_string())?;
    tbl.set("author_bot", msg.author.bot)?;
    Ok(tbl)
}

impl LuaPlugin {
    pub fn load_file(path: &Path) -> Result<Self, String> {
        let code = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let fallback_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("custom_plugin");

        let lua = Lua::new();
        install_rc_globals(&lua).map_err(|e| format!("lua init error: {e}"))?;

        let chunk_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin.lua");
        let plugin_tbl: Table = lua
            .load(&code)
            .set_name(chunk_name)
            .eval()
            .map_err(|e| format!("{chunk_name}: {e}"))?;

        let meta = parse_meta(&plugin_tbl, fallback_id)
            .map_err(|e| format!("{chunk_name} meta error: {e}"))?;
        let settings = parse_settings(&plugin_tbl)
            .map_err(|e| format!("{chunk_name} settings error: {e}"))?;
        let plugin_key = lua
            .create_registry_value(plugin_tbl)
            .map_err(|e| format!("{chunk_name} registry error: {e}"))?;

        Ok(Self {
            lua,
            plugin_key,
            meta,
            settings,
        })
    }

    fn hook_fn(&self, name: &str) -> Option<Function> {
        let tbl: Table = self.lua.registry_value(&self.plugin_key).ok()?;
        tbl.get::<Option<Function>>(name).ok().flatten()
    }
}

pub fn load_from_dir(dir: &Path) -> Vec<(PathBuf, Result<Box<dyn Plugin>, String>)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
        })
        .collect();
    paths.sort();

    for path in paths {
        let res = LuaPlugin::load_file(&path).map(|p| Box::new(p) as Box<dyn Plugin>);
        out.push((path, res));
    }
    out
}

impl Plugin for LuaPlugin {
    fn meta(&self) -> PluginMeta {
        self.meta.clone()
    }

    fn settings(&self) -> Vec<SettingDef> {
        self.settings.clone()
    }

    fn start(&mut self, cx: &Cx) {
        if let Some(f) = self.hook_fn("start") {
            if let Ok(s) = settings_to_lua(&self.lua, cx.settings) {
                if let Err(e) = f.call::<()>(s) {
                    log::error!("Rencord Lua plugin {} start error: {e}", self.meta.id);
                }
            }
        }
    }

    fn stop(&mut self, cx: &Cx) {
        if let Some(f) = self.hook_fn("stop") {
            if let Ok(s) = settings_to_lua(&self.lua, cx.settings) {
                if let Err(e) = f.call::<()>(s) {
                    log::error!("Rencord Lua plugin {} stop error: {e}", self.meta.id);
                }
            }
        }
    }

    fn before_send(&mut self, cx: &Cx, msg: &mut OutgoingMessage) -> bool {
        let Some(f) = self.hook_fn("before_send") else {
            return true;
        };
        let Ok(tbl) = self.lua.create_table() else {
            return true;
        };
        let _ = tbl.set("channel_id", msg.channel_id.0.to_string());
        let _ = tbl.set("content", msg.content.clone());
        let _ = tbl.set("tts", msg.tts);
        let _ = tbl.set("has_reply", msg.message_reference.is_some());
        if let Some(ctx) = cx.context {
            let _ = tbl.set("context", ctx);
        }
        let Ok(s) = settings_to_lua(&self.lua, cx.settings) else {
            return true;
        };

        match f.call::<Value>((tbl.clone(), s)) {
            Ok(Value::Boolean(false)) => false,
            Ok(_) => {
                if let Ok(content) = tbl.get::<String>("content") {
                    msg.content = content;
                }
                if let Ok(tts) = tbl.get::<bool>("tts") {
                    msg.tts = tts;
                }
                true
            }
            Err(e) => {
                log::error!("Rencord Lua plugin {} before_send error: {e}", self.meta.id);
                true
            }
        }
    }

    fn before_edit(&mut self, cx: &Cx, channel: Id, content: &mut String) -> bool {
        let Some(f) = self.hook_fn("before_edit") else {
            return true;
        };
        let Ok(tbl) = self.lua.create_table() else {
            return true;
        };
        let _ = tbl.set("channel_id", channel.0.to_string());
        let _ = tbl.set("content", content.clone());
        let Ok(s) = settings_to_lua(&self.lua, cx.settings) else {
            return true;
        };

        match f.call::<Value>((tbl.clone(), s)) {
            Ok(Value::Boolean(false)) => false,
            Ok(_) => {
                if let Ok(new_content) = tbl.get::<String>("content") {
                    *content = new_content;
                }
                true
            }
            Err(e) => {
                log::error!("Rencord Lua plugin {} before_edit error: {e}", self.meta.id);
                true
            }
        }
    }

    fn message_create(&mut self, cx: &Cx, msg: &mut Message) {
        let Some(f) = self.hook_fn("message_create") else {
            return;
        };
        let (Ok(tbl), Ok(s)) = (message_to_lua(&self.lua, msg), settings_to_lua(&self.lua, cx.settings)) else {
            return;
        };
        match f.call::<()>((tbl.clone(), s)) {
            Ok(()) => {
                if let Ok(c) = tbl.get::<String>("content") {
                    msg.content = c;
                }
            }
            Err(e) => log::error!("Rencord Lua plugin {} message_create error: {e}", self.meta.id),
        }
    }

    fn message_update(&mut self, cx: &Cx, old: &Message, new: &mut Message) {
        let Some(f) = self.hook_fn("message_update") else {
            return;
        };
        let (Ok(old_tbl), Ok(new_tbl), Ok(s)) = (
            message_to_lua(&self.lua, old),
            message_to_lua(&self.lua, new),
            settings_to_lua(&self.lua, cx.settings),
        ) else {
            return;
        };
        match f.call::<()>((old_tbl, new_tbl.clone(), s)) {
            Ok(()) => {
                if let Ok(c) = new_tbl.get::<String>("content") {
                    new.content = c;
                }
            }
            Err(e) => log::error!("Rencord Lua plugin {} message_update error: {e}", self.meta.id),
        }
    }

    fn message_delete(&mut self, cx: &Cx, msg: &mut Message) -> DeleteAction {
        let Some(f) = self.hook_fn("message_delete") else {
            return DeleteAction::Remove;
        };
        let (Ok(tbl), Ok(s)) = (message_to_lua(&self.lua, msg), settings_to_lua(&self.lua, cx.settings)) else {
            return DeleteAction::Remove;
        };
        match f.call::<Value>((tbl.clone(), s)) {
            Ok(Value::Boolean(true)) => {
                if let Ok(c) = tbl.get::<String>("content") {
                    msg.content = c;
                }
                DeleteAction::Keep
            }
            Ok(Value::String(st)) if st.to_str().is_ok_and(|x| x.eq_ignore_ascii_case("keep")) => {
                if let Ok(c) = tbl.get::<String>("content") {
                    msg.content = c;
                }
                DeleteAction::Keep
            }
            Ok(_) => DeleteAction::Remove,
            Err(e) => {
                log::error!("Rencord Lua plugin {} message_delete error: {e}", self.meta.id);
                DeleteAction::Remove
            }
        }
    }

    fn typing(&mut self, cx: &Cx, channel: Id) -> bool {
        let Some(f) = self.hook_fn("typing") else {
            return true;
        };
        let Ok(s) = settings_to_lua(&self.lua, cx.settings) else {
            return true;
        };
        match f.call::<Value>((channel.0.to_string(), s)) {
            Ok(Value::Boolean(false)) => false,
            Ok(_) => true,
            Err(e) => {
                log::error!("Rencord Lua plugin {} typing error: {e}", self.meta.id);
                true
            }
        }
    }

    fn reply_mention(&mut self, cx: &Cx, channel: Id, author: Id) -> bool {
        let Some(f) = self.hook_fn("reply_mention") else {
            return true;
        };
        let Ok(s) = settings_to_lua(&self.lua, cx.settings) else {
            return true;
        };
        match f.call::<Value>((channel.0.to_string(), author.0.to_string(), s)) {
            Ok(Value::Boolean(false)) => false,
            Ok(_) => true,
            Err(e) => {
                log::error!("Rencord Lua plugin {} reply_mention error: {e}", self.meta.id);
                true
            }
        }
    }

    fn message_actions(&self, cx: &Cx, msg: &Message) -> Vec<MessageAction> {
        let Some(f) = self.hook_fn("message_actions") else {
            return Vec::new();
        };
        let (Ok(tbl), Ok(s)) = (message_to_lua(&self.lua, msg), settings_to_lua(&self.lua, cx.settings)) else {
            return Vec::new();
        };
        let Ok(arr) = f.call::<Table>((tbl, s)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in arr.sequence_values::<Table>().flatten() {
            let Ok(id) = item.get::<String>("id") else {
                continue;
            };
            let label = item.get::<String>("label").unwrap_or_else(|_| id.clone());
            let danger = item.get::<bool>("danger").unwrap_or(false);
            out.push(MessageAction {
                id: Cow::Owned(id),
                label,
                danger,
            });
        }
        out
    }

    fn run_message_action(&mut self, cx: &Cx, action: &str, msg: &mut Message) -> ActionOutcome {
        let Some(f) = self.hook_fn("run_message_action") else {
            return ActionOutcome::Nothing;
        };
        let (Ok(tbl), Ok(s)) = (message_to_lua(&self.lua, msg), settings_to_lua(&self.lua, cx.settings)) else {
            return ActionOutcome::Nothing;
        };
        match f.call::<Value>((action.to_string(), tbl.clone(), s)) {
            Ok(val) => {
                if let Ok(c) = tbl.get::<String>("content") {
                    msg.content = c;
                }
                match val {
                    Value::Table(ret) => {
                        if let Ok(translated) = ret.get::<String>("translated") {
                            let source = ret
                                .get::<String>("source")
                                .unwrap_or_else(|_| "Detect language".into());
                            msg.meta.translation = Some((translated, source));
                        } else if ret.get::<bool>("dismiss_translation").unwrap_or(false) {
                            msg.meta.translation = None;
                        }
                        ActionOutcome::Nothing
                    }
                    Value::String(st) if st.to_str().is_ok_and(|x| x.eq_ignore_ascii_case("remove")) => {
                        ActionOutcome::RemoveMessage
                    }
                    _ => ActionOutcome::Nothing,
                }
            }
            Err(e) => {
                log::error!("Rencord Lua plugin {} run_message_action error: {e}", self.meta.id);
                ActionOutcome::Nothing
            }
        }
    }

    fn message_toolbar_actions(&self, cx: &Cx, msg: &Message) -> Vec<MessageAction> {
        let Some(f) = self.hook_fn("message_toolbar_actions") else {
            return Vec::new();
        };
        let (Ok(tbl), Ok(s)) = (message_to_lua(&self.lua, msg), settings_to_lua(&self.lua, cx.settings)) else {
            return Vec::new();
        };
        let Ok(arr) = f.call::<Table>((tbl, s)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in arr.sequence_values::<Table>().flatten() {
            let Ok(id) = item.get::<String>("id") else {
                continue;
            };
            let label = item.get::<String>("label").unwrap_or_else(|_| id.clone());
            let danger = item.get::<bool>("danger").unwrap_or(false);
            out.push(MessageAction {
                id: Cow::Owned(id),
                label,
                danger,
            });
        }
        out
    }

    fn composer_button(&self, cx: &Cx) -> Option<ComposerButton> {
        let f = self.hook_fn("composer_button")?;
        let s = settings_to_lua(&self.lua, cx.settings).ok()?;
        let tbl = f.call::<Option<Table>>(s).ok().flatten()?;
        let id = tbl.get::<String>("id").ok()?;
        let tooltip = tbl.get::<String>("tooltip").unwrap_or_else(|_| id.clone());
        let active = tbl.get::<bool>("active").unwrap_or(false);
        Some(ComposerButton {
            id: Cow::Owned(id),
            tooltip,
            active,
        })
    }

    fn run_composer_action(&mut self, cx: &Cx, action: &str) -> Option<(String, SettingValue)> {
        let f = self.hook_fn("run_composer_action")?;
        let s = settings_to_lua(&self.lua, cx.settings).ok()?;
        let tbl = f.call::<Option<Table>>((action.to_string(), s)).ok().flatten()?;
        let key = tbl.get::<String>("set_key").ok()?;
        let val = tbl.get::<Value>("value").ok()?;
        let sv = match val {
            Value::Boolean(b) => SettingValue::Bool(b),
            Value::Integer(i) => SettingValue::Number(i as f64),
            Value::Number(n) => SettingValue::Number(n),
            Value::String(st) => SettingValue::Text(st.to_str().ok()?.to_string()),
            _ => return None,
        };
        Some((key, sv))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn gemini_translate_lua_loads_and_exposes_hooks() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("plugins")
            .join("gemini_translate.lua");
        let mut plugin = LuaPlugin::load_file(&path).expect("gemini_translate.lua should load");
        let meta = plugin.meta();
        assert_eq!(meta.id.as_ref(), "GeminiTranslate");
        assert_eq!(meta.name.as_ref(), "Translate");
        assert_eq!(meta.vencord_equivalent.as_deref(), Some("Translate"));

        let defs = plugin.settings();
        assert!(defs.iter().any(|d| d.key == "incomingFrom"));
        assert!(defs.iter().any(|d| d.key == "incomingLang"));
        assert!(defs.iter().any(|d| d.key == "outgoingFrom"));
        assert!(defs.iter().any(|d| d.key == "outgoingLang"));
        assert!(defs.iter().any(|d| d.key == "autoTranslateOutgoing"));
        assert!(defs.iter().any(|d| d.key == "geminiApiKey"));
        assert!(defs.iter().any(|d| d.key == "model"));

        let settings = PluginSettings::new(defs, BTreeMap::new());
        let cx = Cx {
            me: None,
            settings: &settings,
            context: None,
        };

        let cb = plugin.composer_button(&cx).expect("composer_button should exist");
        assert_eq!(cb.id.as_ref(), "toggle-auto-translate");
        assert!(!cb.active);

        let toggled = plugin.run_composer_action(&cx, "toggle-auto-translate");
        assert_eq!(
            toggled,
            Some(("autoTranslateOutgoing".to_string(), SettingValue::Bool(true)))
        );

        let msg = Message {
            content: "hello".into(),
            ..Default::default()
        };
        assert_eq!(plugin.message_toolbar_actions(&cx, &msg).len(), 1);

        let mut out = OutgoingMessage {
            content: "hello".into(),
            ..Default::default()
        };
        assert!(plugin.before_send(&cx, &mut out));
        assert_eq!(out.content, "hello");
    }
}
