//! # Rencord
//!
//! RustCord's built-in client-mod system: a native take on Vencord.
//!
//! Vencord plugins patch Discord's web bundle and React tree, which a native
//! client doesn't have. Rencord instead exposes typed hooks at the points
//! Vencord plugins usually patch (sending, editing, incoming messages,
//! deletions, typing and message context menus), so Vencord plugins can be
//! ported natively. Settings are declarative and rendered by the client.

pub mod lua_plugin;
pub mod plugins;
pub mod settings;
pub mod theme;

pub use settings::{PluginSettings, SettingDef, SettingKind, SettingValue};

use discord::model::{Id, Message, OutgoingMessage};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct PluginMeta {
    pub id: Cow<'static, str>,
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub authors: Vec<Cow<'static, str>>,
    /// The Vencord plugin this recreates, if any.
    pub vencord_equivalent: Option<Cow<'static, str>>,
    pub default_enabled: bool,
}

/// Context handed to every hook.
pub struct Cx<'a> {
    /// The logged-in user's id.
    pub me: Option<Id>,
    pub settings: &'a PluginSettings,
    pub context: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteAction {
    /// Drop the message from the client (default Discord behaviour).
    Remove,
    /// Keep the message; the plugin has marked it in `msg.meta`.
    Keep,
}

#[derive(Clone, Debug)]
pub struct MessageAction {
    pub id: Cow<'static, str>,
    pub label: String,
    pub danger: bool,
}

#[derive(Clone, Debug)]
pub struct ComposerButton {
    pub id: Cow<'static, str>,
    pub tooltip: String,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionOutcome {
    Nothing,
    RemoveMessage,
}

/// A Rencord plugin. Every hook has a no-op default, so a plugin only
/// implements what it needs.
pub trait Plugin: Send {
    fn meta(&self) -> PluginMeta;

    fn settings(&self) -> Vec<SettingDef> {
        Vec::new()
    }

    fn start(&mut self, _cx: &Cx) {}
    fn stop(&mut self, _cx: &Cx) {}

    /// Called before a message is sent. Mutate it, or return `false` to cancel.
    fn before_send(&mut self, _cx: &Cx, _msg: &mut OutgoingMessage) -> bool {
        true
    }

    /// Called before an edit is submitted. Return `false` to cancel.
    fn before_edit(&mut self, _cx: &Cx, _channel: Id, _content: &mut String) -> bool {
        true
    }

    /// A message arrived over the gateway.
    fn message_create(&mut self, _cx: &Cx, _msg: &mut Message) {}

    /// A message was edited. `new` starts as a copy of `old` with the update applied.
    fn message_update(&mut self, _cx: &Cx, _old: &Message, _new: &mut Message) {}

    /// A message was deleted.
    fn message_delete(&mut self, _cx: &Cx, _msg: &mut Message) -> DeleteAction {
        DeleteAction::Remove
    }

    /// RustCord is about to send a typing indicator. Return `false` to suppress it.
    fn typing(&mut self, _cx: &Cx, _channel: Id) -> bool {
        true
    }

    /// A reply to `author`'s message in `channel` is being started. Return
    /// `false` to start it with the reply bar's "@" (ping the author) off;
    /// the bar's toggle still has the last word.
    fn reply_mention(&mut self, _cx: &Cx, _channel: Id, _author: Id) -> bool {
        true
    }

    /// Extra entries for a message's context menu.
    fn message_actions(&self, _cx: &Cx, _msg: &Message) -> Vec<MessageAction> {
        Vec::new()
    }

    fn run_message_action(&mut self, _cx: &Cx, _action: &str, _msg: &mut Message) -> ActionOutcome {
        ActionOutcome::Nothing
    }

    /// Extra entries for a message's hover toolbar.
    fn message_toolbar_actions(&self, _cx: &Cx, _msg: &Message) -> Vec<MessageAction> {
        Vec::new()
    }

    /// Optional button in the chat composer bar.
    fn composer_button(&self, _cx: &Cx) -> Option<ComposerButton> {
        None
    }

    /// Handle a click on `composer_button`, optionally returning a setting update.
    fn run_composer_action(&mut self, _cx: &Cx, _action: &str) -> Option<(String, SettingValue)> {
        None
    }
}

pub struct Entry {
    pub plugin: Arc<Mutex<Box<dyn Plugin>>>,
    pub meta: PluginMeta,
    pub enabled: bool,
    pub settings: PluginSettings,
    /// Set if the plugin panicked; it is disabled until restart.
    pub crashed: Option<String>,
    /// Set for custom `.lua` plugins loaded from the plugins directory.
    pub source_path: Option<PathBuf>,
    cached_composer: Mutex<Option<ComposerButton>>,
    cached_toolbar: Mutex<Vec<MessageAction>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginConfig {
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, SettingValue>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThemeConfig {
    /// URL or local file path of the active theme.
    #[serde(default)]
    pub source: Option<String>,
    /// QuickCSS, translated after the theme so it wins.
    #[serde(default)]
    pub quick_css: String,
    /// Base appearance: "dark" (default), "ash" or "onyx".
    #[serde(default)]
    pub base: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    plugins: BTreeMap<String, PluginConfig>,
    #[serde(default)]
    theme: ThemeConfig,
}

pub struct Rencord {
    entries: Vec<Entry>,
    path: Option<PathBuf>,
    me: Option<Id>,
    context: Option<String>,
    pub theme: ThemeConfig,
}

impl Entry {
    /// Run one of the plugin's hooks. A plugin that panics is disabled
    /// instead of taking the client down, and the hook gives `fallback`.
    fn guarded<R>(&mut self, me: Option<Id>, context: Option<&str>, fallback: R, f: impl FnOnce(&mut dyn Plugin, &Cx) -> R) -> R {
        let cx = Cx { me, settings: &self.settings, context };
        let plugin = self.plugin.clone();
        let res = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = match plugin.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::WouldBlock) => return None,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            };
            Some(f(guard.as_mut(), &cx))
        }));
        match res {
            Ok(Some(r)) => r,
            Ok(None) => fallback,
            Err(_) => {
                log::error!("Rencord plugin {} panicked and was disabled", self.meta.id);
                self.enabled = false;
                self.crashed = Some("This plugin crashed and was disabled.".into());
                fallback
            }
        }
    }
}

impl Rencord {
    /// Load built-in plugins and saved settings from `path` (if any).
    pub fn load(path: Option<PathBuf>) -> Self {
        let file: ConfigFile = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut entries: Vec<Entry> = plugins::builtin()
            .into_iter()
            .map(|plugin| {
                let meta = plugin.meta();
                let saved = file.plugins.get(meta.id.as_ref());
                Entry {
                    enabled: saved.map(|s| s.enabled).unwrap_or(meta.default_enabled),
                    settings: PluginSettings::new(
                        plugin.settings(),
                        saved.map(|s| s.settings.clone()).unwrap_or_default(),
                    ),
                    plugin: Arc::new(Mutex::new(plugin)),
                    meta,
                    crashed: None,
                    source_path: None,
                    cached_composer: Mutex::new(None),
                    cached_toolbar: Mutex::new(Vec::new()),
                }
            })
            .collect();

        if let Some(dir) = path.as_ref().and_then(|p| p.parent()).map(|p| p.join("plugins")) {
            let _ = std::fs::create_dir_all(&dir);
            for (src_path, res) in lua_plugin::load_from_dir(&dir) {
                match res {
                    Ok(plugin) => {
                        let meta = plugin.meta();
                        let saved = file.plugins.get(meta.id.as_ref());
                        entries.push(Entry {
                            enabled: saved.map(|s| s.enabled).unwrap_or(meta.default_enabled),
                            settings: PluginSettings::new(
                                plugin.settings(),
                                saved.map(|s| s.settings.clone()).unwrap_or_default(),
                            ),
                            plugin: Arc::new(Mutex::new(plugin)),
                            meta,
                            crashed: None,
                            source_path: Some(src_path),
                            cached_composer: Mutex::new(None),
                            cached_toolbar: Mutex::new(Vec::new()),
                        });
                    }
                    Err(err) => {
                        log::error!("couldn't load custom plugin {}: {err}", src_path.display());
                    }
                }
            }
        }

        let mut r = Self { entries, path, me: None, context: None, theme: file.theme };
        let me = r.me;
        for e in r.entries.iter_mut().filter(|e| e.enabled) {
            e.guarded(me, None, (), |p, cx| p.start(cx));
        }
        r
    }

    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let file = ConfigFile {
            plugins: self
                .entries
                .iter()
                .map(|e| {
                    (
                        e.meta.id.to_string(),
                        PluginConfig { enabled: e.enabled, settings: e.settings.values().clone() },
                    )
                })
                .collect(),
            theme: self.theme.clone(),
        };
        match serde_json::to_string_pretty(&file) {
            Ok(json) => {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = std::fs::write(path, json) {
                    log::error!("couldn't save Rencord config: {e}");
                }
            }
            Err(e) => log::error!("couldn't serialize Rencord config: {e}"),
        }
    }

    pub fn plugins_dir(&self) -> Option<PathBuf> {
        self.path.as_ref().and_then(|p| p.parent()).map(|p| p.join("plugins"))
    }

    pub fn reload_custom(&mut self) -> Vec<String> {
        let me = self.me;
        for e in self.entries.iter_mut().filter(|e| e.source_path.is_some() && e.enabled) {
            e.guarded(me, None, (), |p, cx| p.stop(cx));
        }
        self.entries.retain(|e| e.source_path.is_none());

        let file: ConfigFile = self
            .path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut errors = Vec::new();
        if let Some(dir) = self.plugins_dir() {
            let _ = std::fs::create_dir_all(&dir);
            for (src_path, res) in lua_plugin::load_from_dir(&dir) {
                match res {
                    Ok(plugin) => {
                        let meta = plugin.meta();
                        let saved = file.plugins.get(meta.id.as_ref());
                        let mut entry = Entry {
                            enabled: saved.map(|s| s.enabled).unwrap_or(meta.default_enabled),
                            settings: PluginSettings::new(
                                plugin.settings(),
                                saved.map(|s| s.settings.clone()).unwrap_or_default(),
                            ),
                            plugin: Arc::new(Mutex::new(plugin)),
                            meta,
                            crashed: None,
                            source_path: Some(src_path),
                            cached_composer: Mutex::new(None),
                            cached_toolbar: Mutex::new(Vec::new()),
                        };
                        if entry.enabled {
                            entry.guarded(me, None, (), |p, cx| p.start(cx));
                        }
                        self.entries.push(entry);
                    }
                    Err(err) => {
                        log::error!("couldn't load custom plugin {}: {err}", src_path.display());
                        errors.push(err);
                    }
                }
            }
        }
        errors
    }

    pub fn add_custom_plugin(&mut self, src: &Path) -> Result<String, String> {
        let ext_ok = src
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lua"));
        if !ext_ok {
            return Err("Only .lua plugin files are supported.".into());
        }
        // Validate before copying into the plugins directory.
        let parsed = lua_plugin::LuaPlugin::load_file(src)?;
        let plugin_name = parsed.meta().name.to_string();
        let Some(dir) = self.plugins_dir() else {
            return Err("No config directory available for plugins.".into());
        };
        std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't create plugins dir: {e}"))?;
        let file_name = src
            .file_name()
            .ok_or_else(|| "Invalid plugin file name.".to_string())?;
        let dest = dir.join(file_name);
        if dest != src {
            std::fs::copy(src, &dest).map_err(|e| format!("couldn't copy plugin: {e}"))?;
        }
        let errs = self.reload_custom();
        if let Some(first) = errs.into_iter().next() {
            return Err(first);
        }
        self.save();
        Ok(plugin_name)
    }

    pub fn remove_custom_plugin(&mut self, index: usize) -> Result<(), String> {
        let Some(e) = self.entries.get(index) else {
            return Err("Plugin not found.".into());
        };
        let Some(src_path) = e.source_path.clone() else {
            return Err("Built-in plugins cannot be removed.".into());
        };
        let me = self.me;
        if let Some(e) = self.entries.get_mut(index) {
            if e.enabled {
                e.guarded(me, None, (), |p, cx| p.stop(cx));
            }
        }
        self.entries.remove(index);
        if src_path.exists() {
            std::fs::remove_file(&src_path).map_err(|e| format!("couldn't remove plugin file: {e}"))?;
        }
        self.save();
        Ok(())
    }

    pub fn set_me(&mut self, me: Option<Id>) {
        self.me = me;
    }

    pub fn set_context(&mut self, context: Option<String>) {
        self.context = context;
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The plugin with this id, if it's enabled (for features the client
    /// implements itself, like MessageSelect).
    pub fn enabled(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.enabled && e.meta.id == id)
    }

    pub fn set_enabled(&mut self, index: usize, enabled: bool) {
        let me = self.me;
        let Some(e) = self.entries.get_mut(index) else { return };
        if e.enabled == enabled {
            return;
        }
        e.enabled = enabled;
        if enabled {
            e.crashed = None;
        }
        if enabled {
            e.guarded(me, None, (), |p, cx| p.start(cx));
        } else {
            e.guarded(me, None, (), |p, cx| p.stop(cx));
        }
        self.save();
    }

    pub fn set_setting(&mut self, index: usize, key: &str, value: SettingValue) {
        if let Some(e) = self.entries.get_mut(index) {
            e.settings.set(key, value);
            self.save();
        }
    }

    /// Run `f` for every enabled plugin, isolating panics: a crashing plugin
    /// is disabled instead of taking the client down.
    fn each(&mut self, mut f: impl FnMut(&mut dyn Plugin, &Cx) -> bool) -> bool {
        let me = self.me;
        let ctx = self.context.as_deref();
        for e in self.entries.iter_mut().filter(|e| e.enabled) {
            if !e.guarded(me, ctx, true, &mut f) {
                return false;
            }
        }
        true
    }

    pub fn before_send(&mut self, msg: &mut OutgoingMessage) -> bool {
        self.each(|p, cx| p.before_send(cx, msg))
    }

    pub fn before_edit(&mut self, channel: Id, content: &mut String) -> bool {
        self.each(|p, cx| p.before_edit(cx, channel, content))
    }

    pub fn message_create(&mut self, msg: &mut Message) {
        self.each(|p, cx| {
            p.message_create(cx, msg);
            true
        });
    }

    pub fn message_update(&mut self, old: &Message, new: &mut Message) {
        self.each(|p, cx| {
            p.message_update(cx, old, new);
            true
        });
    }

    /// `Keep` if any plugin wants to keep the message.
    pub fn message_delete(&mut self, msg: &mut Message) -> DeleteAction {
        let mut action = DeleteAction::Remove;
        self.each(|p, cx| {
            if p.message_delete(cx, msg) == DeleteAction::Keep {
                action = DeleteAction::Keep;
            }
            true
        });
        action
    }

    pub fn typing(&mut self, channel: Id) -> bool {
        self.each(|p, cx| p.typing(cx, channel))
    }

    /// Whether a new reply to `author` starts with its ping on.
    pub fn reply_mention(&mut self, channel: Id, author: Id) -> bool {
        self.each(|p, cx| p.reply_mention(cx, channel, author))
    }

    /// (plugin index, action) pairs for a message's context menu.
    pub fn message_actions(&self, msg: &Message) -> Vec<(usize, MessageAction)> {
        let me = self.me;
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.enabled)
            .flat_map(|(i, e)| {
                let cx = Cx { me, settings: &e.settings, context: self.context.as_deref() };
                // (A menu is drawn from `&self`: a plugin that panics here
                // just offers nothing, and is disabled by its next hook.)
                catch_unwind(AssertUnwindSafe(|| match e.plugin.try_lock() {
                    Ok(guard) => guard.message_actions(&cx, msg),
                    Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
                    Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().message_actions(&cx, msg),
                }))
                .unwrap_or_default()
                .into_iter()
                .map(move |a| (i, a))
            })
            .collect()
    }

    pub fn run_message_action(&mut self, index: usize, action: &str, msg: &mut Message) -> ActionOutcome {
        let me = self.me;
        let ctx = self.context.as_deref();
        match self.entries.get_mut(index) {
            Some(e) if e.enabled => e.guarded(me, ctx, ActionOutcome::Nothing, |p, cx| p.run_message_action(cx, action, msg)),
            _ => ActionOutcome::Nothing,
        }
    }

    pub fn spawn_message_action(
        &self,
        index: usize,
        action: &str,
        mut msg: Message,
        done: impl FnOnce(Message, ActionOutcome) + Send + 'static,
    ) {
        let Some(e) = self.entries.get(index).filter(|e| e.enabled) else {
            return;
        };
        let plugin = e.plugin.clone();
        let settings = e.settings.clone();
        let me = self.me;
        let context = self.context.clone();
        let action = action.to_string();
        std::thread::spawn(move || {
            let cx = Cx {
                me,
                settings: &settings,
                context: context.as_deref(),
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut guard = plugin.lock().unwrap_or_else(|err| err.into_inner());
                guard.run_message_action(&cx, &action, &mut msg)
            }))
            .unwrap_or(ActionOutcome::Nothing);
            done(msg, outcome);
        });
    }

    pub fn has_custom_before_send(&self) -> bool {
        self.entries.iter().any(|e| e.enabled && e.source_path.is_some())
    }

    pub fn spawn_before_send(
        &self,
        mut msg: OutgoingMessage,
        done: impl FnOnce(OutgoingMessage, bool) + Send + 'static,
    ) {
        let active: Vec<(Arc<Mutex<Box<dyn Plugin>>>, PluginSettings)> = self
            .entries
            .iter()
            .filter(|e| e.enabled)
            .map(|e| (e.plugin.clone(), e.settings.clone()))
            .collect();
        let me = self.me;
        let context = self.context.clone();
        std::thread::spawn(move || {
            let mut allowed = true;
            for (plugin, settings) in active {
                let cx = Cx {
                    me,
                    settings: &settings,
                    context: context.as_deref(),
                };
                let ok = catch_unwind(AssertUnwindSafe(|| {
                    let mut guard = plugin.lock().unwrap_or_else(|err| err.into_inner());
                    guard.before_send(&cx, &mut msg)
                }))
                .unwrap_or(true);
                if !ok {
                    allowed = false;
                    break;
                }
            }
            done(msg, allowed);
        });
    }

    /// (plugin index, action) pairs for a message's hover toolbar.
    pub fn message_toolbar_actions(&self, msg: &Message) -> Vec<(usize, MessageAction)> {
        let me = self.me;
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.enabled)
            .flat_map(|(i, e)| {
                let cx = Cx { me, settings: &e.settings, context: None };
                let list = catch_unwind(AssertUnwindSafe(|| match e.plugin.try_lock() {
                    Ok(guard) => {
                        let res = guard.message_toolbar_actions(&cx, msg);
                        if let Ok(mut c) = e.cached_toolbar.lock() {
                            *c = res.clone();
                        }
                        res
                    }
                    Err(std::sync::TryLockError::WouldBlock) => e
                        .cached_toolbar
                        .lock()
                        .map(|c| c.clone())
                        .unwrap_or_default(),
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        p.into_inner().message_toolbar_actions(&cx, msg)
                    }
                }))
                .unwrap_or_default();
                list.into_iter().map(move |a| (i, a))
            })
            .collect()
    }

    /// (plugin index, button) pairs for the chat composer bar.
    pub fn composer_buttons(&self) -> Vec<(usize, ComposerButton)> {
        let me = self.me;
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.enabled)
            .filter_map(|(i, e)| {
                let cx = Cx { me, settings: &e.settings, context: None };
                let btn = catch_unwind(AssertUnwindSafe(|| match e.plugin.try_lock() {
                    Ok(guard) => {
                        let res = guard.composer_button(&cx);
                        if let Ok(mut c) = e.cached_composer.lock() {
                            *c = res.clone();
                        }
                        res
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        e.cached_composer.lock().ok().and_then(|c| c.clone())
                    }
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        p.into_inner().composer_button(&cx)
                    }
                }))
                .ok()
                .flatten();
                btn.map(|b| (i, b))
            })
            .collect()
    }

    pub fn run_composer_action(&mut self, index: usize, action: &str) {
        let me = self.me;
        let update = match self.entries.get_mut(index) {
            Some(e) if e.enabled => e.guarded(me, None, None, |p, cx| p.run_composer_action(cx, action)),
            _ => None,
        };
        if let Some((key, value)) = update {
            if let Some(e) = self.entries.get_mut(index) {
                e.settings.set(&key, value);
            }
            self.save();
        }
    }
}
