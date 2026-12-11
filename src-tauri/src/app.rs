//! Команди для інтерфейсу. Тонкий шар над ядром: стан застосунку, вікна, події.
use crate::accounts::{self, Account, AccountView};
use crate::content::{self, Kind};
use crate::ctx::Ctx;
use crate::error::{err, Error, Result};
use crate::instances::{self, Instance, NewInstance};
use crate::launch::{self, Auth, Options};
use crate::logparse::LogLine;
use crate::mojang::{self, install, java};
use crate::paths::Paths;
use crate::settings::{self, Settings};
use crate::{loaders, modrinth, news, servers, skinlib, skins, tasks, util};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_opener::OpenerExt;

pub struct AppState {
    pub settings: RwLock<Settings>,
    pub http: reqwest::Client,
    pub accounts: tokio::sync::Mutex<Vec<Account>>,
    pub app: AppHandle,
    preparing: Mutex<HashSet<String>>,
    /// Аргументи WebView2 на весь сеанс: усі вікна мусять мати однакові (одне середовище).
    pub browser_args: String,
}

type S<'a> = State<'a, Arc<AppState>>;

impl AppState {
    pub fn new(app: AppHandle) -> AppState {
        let settings = Settings::load();
        let lang = if settings.language == "en" { "en-US" } else { "uk" };
        let mut list = accounts::load();
        if crate::lia::migrate(&mut list) {
            let _ = accounts::save(&list);
        }
        AppState {
            // Перші три це типові прапорці Tauri, а --lang задає мову веб-сторінок (вхід Microsoft).
            browser_args: format!("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --lang={lang}"),
            settings: RwLock::new(settings),
            http: crate::net::client(),
            accounts: tokio::sync::Mutex::new(list),
            app,
            preparing: Mutex::new(HashSet::new()),
        }
    }

    pub fn ctx(&self) -> Ctx {
        let s = self.settings.read().unwrap();
        let app = self.app.clone();
        Ctx {
            paths: Paths::new(s.data_root()),
            http: self.http.clone(),
            emit: Arc::new(move |ev, payload| {
                let _ = app.emit(ev, payload);
            }),
            concurrency: s.concurrency as usize,
        }
    }

    fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut s = self.settings.write().unwrap();
        f(&mut s);
        s.save()
    }

    /// Дозволяє показувати в інтерфейсі файли збірок (іконки, світи, скріншоти) через asset://.
    /// Лише instances/: тека даних може бути будь-де (хоч корінь диска), а поруч лежать акаунти.
    pub fn allow_assets(&self) {
        let dir = self.ctx().paths.instances();
        let _ = self.app.asset_protocol_scope().allow_directory(&dir, true);
    }
}

/// Збірка зайнята (готується до запуску, відновлюється, оновлюється): поки живе, її не запустити
/// вдруге, не відновити й не видалити.
struct Busy<'a>(&'a Mutex<HashSet<String>>, String);

impl<'a> Busy<'a> {
    fn new(set: &'a Mutex<HashSet<String>>, id: &str) -> Result<Self> {
        if !set.lock().unwrap().insert(id.to_string()) {
            return Err(err("busy", "збірка зайнята іншою операцією"));
        }
        Ok(Busy(set, id.to_string()))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Змінює збірку, перечитавши її з диска: поки йшло завантаження, її могли змінити в налаштуваннях.
fn edit_instance(paths: &Paths, id: &str, f: impl FnOnce(&mut Instance)) -> Result<()> {
    let mut i = instances::get(paths, id)?;
    f(&mut i);
    instances::save(paths, &i)
}

/// Шляхи даних, лише якщо `id` справжньої збірки. Інакше `..\..` чи абсолютний шлях вели б у чужу `.minecraft`.
fn inst_paths(state: &AppState, id: &str) -> Result<Paths> {
    let paths = state.ctx().paths;
    instances::get(&paths, id)?;
    Ok(paths)
}

/// Старт: підхопити ігри, що працюють з минулого сеансу, і прибрати тимчасові файли.
pub fn startup(state: &AppState) {
    let ctx = state.ctx();
    tauri::async_runtime::spawn(async move {
        let p = ctx.paths.clone();
        // Прибираємо лише своє: тека даних може бути чужою текою, де вже є temp чи natives.
        for e in std::fs::read_dir(p.temp()).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if ["modpack-", "base-", "installer-"].iter().any(|pre| name.starts_with(pre)) {
                let _ = if e.path().is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
            }
        }
        for inst in instances::list(&p) {
            launch::adopt(&ctx, &inst.id, &p.instance_dir(&inst.id));
        }
        // Нативні бібліотеки запущених ігор зайняті, тож їх не чіпаємо.
        let running: Vec<String> = launch::running().iter().map(|g| format!("{}-", g.instance_id)).collect();
        for e in std::fs::read_dir(p.natives_root()).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // Наші теки звуться «збірка-час».
            let ours = name.rsplit_once('-').is_some_and(|(_, ms)| !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()));
            if ours && !running.iter().any(|r| name.starts_with(r)) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    });
}

// ---------------------------------------------------------------- загальне

#[tauri::command]
pub async fn app_info(state: S<'_>) -> Result<Value> {
    let ctx = state.ctx();
    Ok(json!({
        // Версію беремо з tauri.conf.json, саме її порівнює автооновлення.
        "version": state.app.package_info().version.to_string(),
        "dataDir": ctx.paths.root,
        "configDir": Paths::config_home(),
        "totalMemoryMb": settings::total_memory_mb(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    }))
}

/// Сервер ЛІЇ відповідає 426, якщо ця версія лаунчера застаріла. Тоді інтерфейс вимагає оновитися.
/// Без мережі лаунчер працює як завжди.
#[tauri::command]
pub async fn launcher_outdated(state: S<'_>) -> Result<bool> {
    let r = state.http.get(format!("{}/health", crate::lia::api())).timeout(std::time::Duration::from_secs(10)).send().await;
    Ok(r.is_ok_and(|r| r.status().as_u16() == 426))
}

#[tauri::command]
pub async fn open_url(state: S<'_>, url: String) -> Result<()> {
    let ok = url::Url::parse(&url).is_ok_and(|u| matches!(u.scheme(), "https" | "http"));
    if !ok {
        return Err(err("invalid", "дозволені лише посилання http(s)"));
    }
    state.app.opener().open_url(url, None::<&str>).map_err(|e| err("open", e.to_string()))
}

/// Відкриває теку чи файл у провіднику, але лише в межах даних лаунчера.
#[tauri::command]
pub async fn open_path(state: S<'_>, path: String, reveal: Option<bool>) -> Result<()> {
    let p = PathBuf::from(&path);
    let allowed = state.ctx().paths.contains(&p) || p.starts_with(Paths::config_home());
    if !allowed || path.contains("..") {
        return Err(err("invalid", "шлях поза теками лаунчера"));
    }
    let reveal = reveal.unwrap_or(false);
    // Файл відкриваємо лише як текст: модпак міг покласти в збірку .bat чи .exe.
    let text = p.extension().and_then(|e| e.to_str()).is_some_and(|e| ["txt", "log"].contains(&e.to_ascii_lowercase().as_str()));
    if !reveal && p.is_file() && !text {
        return Err(err("invalid", "цей файл можна лише показати в теці"));
    }
    // Теку створюємо (logs/ немає до першого запуску), але не на місці зниклого скріншота.
    if !p.exists() && !reveal {
        std::fs::create_dir_all(&p)?;
    }
    let r = if reveal { state.app.opener().reveal_item_in_dir(&p) } else { state.app.opener().open_path(path, None::<&str>) };
    r.map_err(|e| err("open", e.to_string()))
}

#[tauri::command]
pub fn task_cancel(id: u64) {
    tasks::cancel(id);
}

#[tauri::command]
pub async fn settings_get(state: S<'_>) -> Result<Settings> {
    Ok(state.settings())
}

#[tauri::command]
pub async fn settings_set(state: S<'_>, settings: Settings) -> Result<Settings> {
    let mut s = settings;
    s.sanitize();
    if let Some(dir) = &s.data_dir {
        let p = PathBuf::from(dir);
        if !p.is_absolute() {
            return Err(err("invalid", "тека даних має бути повним шляхом"));
        }
        std::fs::create_dir_all(&p)?;
    }
    if state.settings().data_root() != s.data_root() && !launch::running().is_empty() {
        return Err(err("busy", "закрийте гру перед зміною теки даних"));
    }
    s.save()?;
    *state.settings.write().unwrap() = s.clone();
    state.allow_assets();
    Ok(s)
}

#[tauri::command]
pub async fn java_probe(path: String) -> Result<Value> {
    let line = java::probe(&PathBuf::from(&path)).await?;
    Ok(json!({ "line": line, "major": java::parse_major(&line) }))
}

// ---------------------------------------------------------------- версії й модлоадери

#[tauri::command]
pub async fn versions_list(state: S<'_>, refresh: Option<bool>) -> Result<Value> {
    let m = mojang::manifest(&state.ctx(), refresh.unwrap_or(false)).await?;
    let versions: Vec<Value> = m.versions.iter().map(|v| json!({ "id": v.id, "kind": v.kind, "releaseTime": v.release_time })).collect();
    Ok(json!({ "latest": m.latest, "versions": versions }))
}

#[tauri::command]
pub async fn loader_versions(state: S<'_>, loader: String, mc: String) -> Result<Vec<loaders::LoaderVersion>> {
    loaders::versions(&state.ctx(), &loader, &mc).await
}

#[tauri::command]
pub async fn loader_games(state: S<'_>, loader: String) -> Result<Vec<String>> {
    loaders::supported_games(&state.ctx(), &loader).await
}

// ---------------------------------------------------------------- збірки

#[tauri::command]
pub async fn instances_list(state: S<'_>) -> Result<Vec<Instance>> {
    let paths = state.ctx().paths;
    Ok(tokio::task::spawn_blocking(move || instances::list(&paths)).await.unwrap_or_default())
}

#[tauri::command]
pub async fn instance_get(state: S<'_>, id: String) -> Result<Instance> {
    instances::get(&state.ctx().paths, &id)
}

/// Shotam у списку серверів нової збірки (якщо на головній його не вимкнули).
async fn seed_servers(state: &AppState, inst: &Instance) {
    if state.settings().show_featured {
        let ctx = state.ctx();
        servers::seed_servers(&ctx.paths.game_dir(&inst.id), &servers::featured(&ctx).await);
    }
}

#[tauri::command]
pub async fn instance_create(state: S<'_>, spec: NewInstance) -> Result<Instance> {
    let inst = instances::create(&state.ctx().paths, spec)?;
    seed_servers(&state, &inst).await;
    state.app.emit("instances-changed", ()).ok();
    Ok(inst)
}

/// Відрізняє «поле не передано» (None) від «скинути на загальне» (Some(None), JSON null).
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> std::result::Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstancePatch {
    name: Option<String>,
    icon: Option<String>,
    mc_version: Option<String>,
    loader: Option<String>,
    #[serde(default, deserialize_with = "present")]
    loader_version: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    memory_mb: Option<Option<u32>>,
    #[serde(default, deserialize_with = "present")]
    java_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    jvm_args: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    width: Option<Option<u32>>,
    #[serde(default, deserialize_with = "present")]
    height: Option<Option<u32>>,
    #[serde(default, deserialize_with = "present")]
    fullscreen: Option<Option<bool>>,
}

#[tauri::command]
pub async fn instance_update(state: S<'_>, id: String, patch: InstancePatch) -> Result<Instance> {
    let paths = state.ctx().paths;
    let mut i = instances::get(&paths, &id)?;
    if let Some(n) = patch.name {
        i.name = instances::validate_name(&n)?;
    }
    if let Some(v) = patch.icon {
        i.icon = v;
    }
    let mut reinstall = false;
    if let Some(v) = patch.mc_version.filter(|v| *v != i.mc_version) {
        install::check_id(&v)?;
        i.mc_version = v;
        reinstall = true;
    }
    if let Some(v) = patch.loader.filter(|v| *v != i.loader) {
        if !instances::LOADERS.contains(&v.as_str()) {
            return Err(err("invalid", "невідомий модлоадер"));
        }
        i.loader = v;
        reinstall = true;
    }
    if let Some(v) = patch.loader_version.filter(|v| *v != i.loader_version) {
        i.loader_version = v;
        reinstall = true;
    }
    if reinstall {
        if launch::get(&id).is_some() || state.preparing.lock().unwrap().contains(&id) {
            return Err(err("busy", "закрийте гру перед зміною версії"));
        }
        i.version_id = (i.loader == "vanilla").then(|| i.mc_version.clone());
        if i.loader == "vanilla" {
            i.loader_version = None;
        }
    }
    if let Some(v) = patch.memory_mb {
        i.memory_mb = v.map(|m| m.clamp(512, settings::total_memory_mb().max(2048) as u32));
    }
    if let Some(v) = patch.java_path {
        i.java_path = v.filter(|s| !s.trim().is_empty());
    }
    if let Some(v) = patch.jvm_args {
        i.jvm_args = v.filter(|s| !s.trim().is_empty());
    }
    if let Some(v) = patch.width {
        i.width = v.map(|w| w.clamp(320, 7680));
    }
    if let Some(v) = patch.height {
        i.height = v.map(|h| h.clamp(240, 4320));
    }
    if let Some(v) = patch.fullscreen {
        i.fullscreen = v;
    }
    instances::save(&paths, &i)?;
    state.app.emit("instances-changed", ()).ok();
    Ok(i)
}

#[tauri::command]
pub async fn instance_set_icon_file(state: S<'_>, id: String, path: String) -> Result<Instance> {
    let paths = state.ctx().paths;
    let mut i = instances::get(&paths, &id)?;
    let big = std::fs::metadata(&path)?.len() > 4 * 1024 * 1024;
    let bytes = if big { Vec::new() } else { std::fs::read(&path)? };
    if big || !(bytes.starts_with(b"\x89PNG") || bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(b"RIFF")) {
        return Err(err("invalid_image", "потрібне зображення PNG, JPEG або WebP до 4 МБ"));
    }
    util::write_atomic(&paths.instance_dir(&id).join("icon.png"), &bytes)?;
    i.icon = format!("custom:{}", util::now_ms());
    instances::save(&paths, &i)?;
    state.app.emit("instances-changed", ()).ok();
    Ok(i)
}

#[tauri::command]
pub async fn instance_delete(state: S<'_>, id: String) -> Result<()> {
    // Busy, а не лише перевірка: інакше запуск чи оновлення почнеться, поки тека їде в кошик.
    let _busy = Busy::new(&state.preparing, &id)?;
    if launch::get(&id).is_some() {
        return Err(err("busy", "збірка зараз запущена"));
    }
    let paths = state.ctx().paths;
    let i = id.clone();
    tokio::task::spawn_blocking(move || instances::delete(&paths, &i)).await.map_err(|e| err("io", e.to_string()))??;
    state.app.emit("instances-changed", ()).ok();
    Ok(())
}

#[tauri::command]
pub async fn instance_duplicate(state: S<'_>, id: String, suffix: String) -> Result<Instance> {
    // Копія взяла б і .running (лаунчер після перезапуску вважав би запущеними обидві),
    // а відкритий світ тримає session.lock, і копіювання обірвалось би посередині.
    if launch::get(&id).is_some() {
        return Err(err("already_running", "закрийте гру, щоб скопіювати збірку"));
    }
    let paths = state.ctx().paths;
    let inst = tokio::task::spawn_blocking(move || instances::duplicate(&paths, &id, &suffix)).await.map_err(|e| err("io", e.to_string()))??;
    state.app.emit("instances-changed", ()).ok();
    Ok(inst)
}

#[tauri::command]
pub async fn instance_folder(state: S<'_>, id: String, sub: Option<String>) -> Result<String> {
    let p = content::game_path(&inst_paths(&state, &id)?, &id, sub.as_deref().unwrap_or(""))?;
    Ok(p.display().to_string())
}

#[derive(Deserialize, Clone)]
pub struct ServerTarget {
    host: String,
    port: Option<u16>,
}

#[tauri::command]
pub async fn instance_launch(state: S<'_>, id: String, server: Option<ServerTarget>, world: Option<String>, friends: Option<bool>) -> Result<()> {
    if let Some(w) = &world {
        if w.is_empty() || w.contains(['/', '\\']) || w == ".." {
            return Err(err("invalid", "неприпустима назва світу"));
        }
    }
    launch_instance(state.inner().clone(), id, server.map(|s| (s.host, s.port.unwrap_or(25565))), world, friends.unwrap_or(false)).await
}

#[tauri::command]
pub async fn instance_repair(state: S<'_>, id: String) -> Result<()> {
    let ctx = state.ctx();
    let inst = instances::get(&ctx.paths, &id)?;
    // Файли запущеної гри зайняті, а паралельний запуск качав би ті самі файли.
    if launch::get(&id).is_some() {
        return Err(err("already_running", "закрийте гру перед відновленням"));
    }
    let _busy = Busy::new(&state.preparing, &id)?;
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = async {
        let vid = loaders::ensure(&ctx, &inst.loader, &inst.mc_version, inst.loader_version.as_deref(), None, &task).await?;
        let prep = install::prepare(&ctx, &vid, &task, true).await?;
        java::ensure_runtime(&ctx, &prep.json.java_component(), &task, true).await?;
        edit_instance(&ctx.paths, &id, |i| i.version_id = Some(vid))
    }
    .await;
    task.finish(&r);
    r
}

#[tauri::command]
pub fn instance_kill(id: String) -> bool {
    launch::kill(&id)
}

#[tauri::command]
pub fn game_log(id: String) -> Vec<LogLine> {
    launch::log_of(&id)
}

#[tauri::command]
pub fn games_running() -> Vec<Value> {
    launch::running().iter().map(|g| json!({ "instanceId": g.instance_id, "pid": g.pid, "started": g.started })).collect()
}

async fn selected_account(state: &AppState) -> Result<Account> {
    let sel = state.settings().selected_account;
    let mut list = state.accounts.lock().await;
    let idx = list
        .iter()
        .position(|a| Some(&a.id) == sel.as_ref())
        .or(if list.is_empty() { None } else { Some(0) })
        .ok_or_else(|| err("no_account", "додайте акаунт, щоб грати"))?;
    let client_id = state.settings().client_id();
    let acc = &mut list[idx];
    match accounts::ensure_fresh(&state.http, &client_id, acc).await {
        Ok(true) => accounts::save(&list)?,
        Ok(false) => {}
        // Без мережі граємо зі старим токеном: одиночна гра працює, онлайн-сервери ні.
        Err(Error::Net(_)) => {}
        // Оновлення почалось заздалегідь, а старий токен ще дійсний: збій Xbox не має блокувати гру.
        Err(_) if acc.ms.as_ref().is_some_and(|m| m.expires_at > util::now_ms()) => {}
        Err(e) => return Err(e),
    }
    Ok(list[idx].clone())
}

/// `friends` вмикає «Грати з друзями»: ліцензія входить через ЛІЮ, щоб у її LAN-світ могли зайти й пірати
/// (ціною офіційних онлайн-серверів у цьому запуску). Офлайн-нік з ЛІЯ ID входить через ЛІЮ завжди.
pub async fn launch_instance(state: Arc<AppState>, id: String, server: Option<(String, u16)>, world: Option<String>, friends: bool) -> Result<()> {
    let ctx = state.ctx();
    // Busy до читання збірки: інакше видалення встигло б між перевіркою й запуском.
    let busy = Busy::new(&state.preparing, &id)?;
    let inst = instances::get(&ctx.paths, &id)?;
    if launch::get(&id).is_some() {
        return Err(err("already_running", "ця збірка вже запущена"));
    }
    // Збірка сервера (з кнопки на головній чи з бібліотеки) дотягує нові моди з його списку.
    if inst.featured.is_some() {
        let f = servers::featured(&ctx).await;
        if inst.featured.as_deref() == Some(f.id.as_str()) && inst.mc_version == f.mc_version && inst.loader == f.loader {
            sync_featured_mods(&ctx, &inst, &f).await?;
        }
    }
    let settings = state.settings();
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r: Result<()> = async {
        let account = selected_account(&state).await?;
        let vid = loaders::ensure(&ctx, &inst.loader, &inst.mc_version, inst.loader_version.as_deref(), inst.version_id.as_deref(), &task).await?;
        if inst.version_id.as_deref() != Some(&vid) {
            edit_instance(&ctx.paths, &id, |i| i.version_id = Some(vid.clone()))?;
        }
        let prep = install::prepare(&ctx, &vid, &task, false).await?;
        let java = match inst.java_path.clone().or(settings.java_path.clone()) {
            Some(p) => java::console_variant(&PathBuf::from(p)),
            None => java::ensure_runtime(&ctx, &prep.json.java_component(), &task, false).await?,
        };
        task.stage("launch", 0, "");
        let game_dir = ctx.paths.game_dir(&id);
        // На першому запуску гра показує вітання «Доступність», і швидкий вхід у світ чи на сервер
        // чекає, поки його закриють. Для нової збірки позначаємо вітання пройденим.
        if (server.is_some() || world.is_some()) && !game_dir.join("options.txt").exists() {
            std::fs::create_dir_all(&game_dir)?;
            std::fs::write(game_dir.join("options.txt"), "onboardAccessibility:false\n")?;
        }
        let natives_dir = ctx.paths.natives_root().join(format!("{id}-{}", util::now_ms()));
        install::extract_natives(&prep.natives, &natives_dir)?;
        if let Some(install::LegacyAssets::Resources(pairs)) = &prep.legacy_assets {
            install::copy_assets(pairs, &game_dir.join("resources"), &task)?;
        }
        let ms = account.ms.clone();
        let mut jvm_args = launch::split_args(inst.jvm_args.as_deref().unwrap_or(&settings.jvm_args));
        let mut auth = Auth {
            name: account.name.clone(),
            uuid: account.uuid.clone(),
            token: ms.as_ref().map(|m| m.access_token.clone()).unwrap_or_else(|| "0".into()),
            user_type: if ms.is_some() { "msa" } else { "legacy" },
            xuid: ms.as_ref().map(|m| m.xuid.clone()).unwrap_or_else(|| "0".into()),
        };
        // Вхід через ЛІЮ (authlib-injector): друзі заходять у LAN-світ і бачать скін з ЛІЯ ID.
        let lia_session = crate::lia::session();
        if friends && lia_session.is_none() {
            return Err(err("lia_none", "увійдіть у ЛІЯ ID, щоб грати з друзями"));
        }
        let mut via_lia = false;
        if let Some(s) = lia_session.as_ref().filter(|_| account.kind == "offline" || (friends && account.kind == "microsoft")) {
            // Без authlib-injector (GitHub недоступний) офлайн-нік теж грає, просто не через ЛІЮ.
            let lia = async { Ok::<_, Error>((crate::lia::injector(&ctx).await?, crate::lia::game_session(&state.http, s, &account).await?)) }.await;
            match lia {
                Ok((jar, (token, uuid, name))) => {
                    jvm_args.splice(0..0, crate::lia::jvm_args(&jar));
                    auth.token = token;
                    auth.uuid = uuid;
                    auth.name = name;
                    // Токен тепер від ЛІЇ: для authlib-injector тип завжди «mojang», інакше гра піде з ним до Microsoft.
                    auth.user_type = "mojang";
                    via_lia = true;
                }
                Err(e) if friends => return Err(e),
                // Офлайн-нік без ЛІЇ (немає мережі, нік зайнятий), але гра все одно запускається.
                Err(e) => {
                    state.app.emit("lia-warning", json!({ "message": e.to_string() })).ok();
                }
            }
        }
        crate::lia::set_lia_game(&id, via_lia);
        let opts = Options {
            game_dir: game_dir.clone(),
            natives_dir: natives_dir.clone(),
            memory_mb: inst.memory_mb.unwrap_or(settings.memory_mb),
            jvm_args,
            resolution: (inst.width.unwrap_or(settings.width), inst.height.unwrap_or(settings.height)),
            fullscreen: inst.fullscreen.unwrap_or(settings.fullscreen),
            server: server.clone(),
            world: world.clone(),
            auth,
        };
        let args = launch::build_args(&prep, &ctx.paths, &opts);
        let paths = ctx.paths.clone();
        let app = state.app.clone();
        let on_launch = settings.on_launch.clone();
        launch::spawn(&ctx, &id, &java, args, &game_dir, natives_dir, move |exit| {
            crate::lia::unshare(&exit.instance_id);
            crate::lia::set_lia_game(&exit.instance_id, false);
            if let Ok(mut i) = instances::get(&paths, &exit.instance_id) {
                i.play_time += ((util::now_ms() - exit.started).max(0) / 1000) as u64;
                i.last_played = Some(exit.started);
                let _ = instances::save(&paths, &i);
            }
            let _ = app.emit("instances-changed", ());
            if on_launch == "minimize" || exit.crash.is_some() {
                crate::bring_to_front(&app);
            }
        })?;
        edit_instance(&ctx.paths, &id, |i| i.last_played = Some(util::now_ms()))?;
        state.update_settings(|s| s.last_instance = Some(id.clone()))?;
        Ok(())
    }
    .await;
    drop(busy);
    task.finish(&r);
    if r.is_ok() {
        state.app.emit("instances-changed", ()).ok();
        if let Some(w) = state.app.get_webview_window("main") {
            match settings.on_launch.as_str() {
                "minimize" => {
                    let _ = w.minimize();
                }
                "close" => {
                    // Гра це окремий процес, вона працює далі й без лаунчера.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    state.app.exit(0);
                }
                _ => {}
            }
        }
    }
    r
}

// ---------------------------------------------------------------- закріплений сервер

#[tauri::command]
pub async fn featured_get(state: S<'_>) -> Result<servers::Featured> {
    Ok(servers::featured(&state.ctx()).await)
}

#[tauri::command]
pub async fn server_ping(host: String, port: Option<u16>) -> Result<servers::Status> {
    servers::ping(&host, port.unwrap_or(25565)).await
}

/// «Грати на Shotam»: своя збірка під версію сервера з потрібними модами і швидкий вхід.
#[tauri::command]
pub async fn featured_play(state: S<'_>) -> Result<String> {
    // Спершу акаунт, щоб не качати збірку, з якою однаково не можна зайти.
    if state.accounts.lock().await.is_empty() {
        return Err(err("no_account", "додайте акаунт, щоб грати"));
    }
    let ctx = state.ctx();
    let f = servers::featured(&ctx).await;
    let existing = instances::list(&ctx.paths).into_iter().find(|i| i.featured.as_deref() == Some(f.id.as_str()));
    let mut inst = match existing {
        Some(i) => i,
        None => {
            let mut i = instances::create(
                &ctx.paths,
                NewInstance { name: f.name.clone(), mc_version: f.mc_version.clone(), loader: f.loader.clone(), loader_version: None, icon: Some("featured:shotam".into()) },
            )?;
            i.featured = Some(f.id.clone());
            instances::save(&ctx.paths, &i)?;
            i
        }
    };
    // Сервер перейшов на іншу версію, тож переводимо збірку слідом.
    if inst.mc_version != f.mc_version || inst.loader != f.loader {
        inst.mc_version = f.mc_version.clone();
        inst.loader = f.loader.clone();
        inst.loader_version = None;
        inst.version_id = (f.loader == "vanilla").then(|| f.mc_version.clone());
        instances::save(&ctx.paths, &inst)?;
    }
    // Сервер у списку «Мультиплеєр», навіть якщо гравець його звідти прибрав.
    servers::seed_servers(&ctx.paths.game_dir(&inst.id), &f);
    state.app.emit("instances-changed", ()).ok();
    let id = inst.id.clone();
    launch_instance(state.inner().clone(), id.clone(), Some((f.address.clone(), f.port)), None, false).await?;
    Ok(id)
}

/// Дотягує в збірку сервера моди з його списку: нові з'являються в гравців при наступному запуску.
async fn sync_featured_mods(ctx: &Ctx, inst: &Instance, f: &servers::Featured) -> Result<()> {
    let mods_dir = ctx.paths.game_dir(&inst.id).join("mods");
    for slug in &f.remove_mods {
        let p = match modrinth::project(ctx, slug).await {
            Ok(p) => p,
            Err(Error::Net(_)) => break,
            Err(_) => continue,
        };
        let Some(pid) = p["id"].as_str().filter(|s| !s.is_empty()) else { continue };
        for name in content::Index::load(&ctx.paths, &inst.id).files_of(pid) {
            for file in [name.clone(), format!("{name}.disabled")] {
                if mods_dir.join(&file).exists() {
                    // Файл зайнятий: граємо як є, наступний запуск спробує знову.
                    let _ = content::remove(&ctx.paths, &inst.id, Kind::Mods, &file);
                }
            }
        }
    }
    // Моди за посиланням, яких у списку вже немає: нова версія чи переїзд на Modrinth.
    // Лише за списком із сайту: вбудований їх не знає, і збій сайту не має прибирати мод.
    let index = content::Index::load(&ctx.paths, &inst.id);
    let stale: Vec<String> = if f.remote { index.files_of(servers::DIRECT).into_iter().filter(|n| !f.direct_mods.iter().any(|d| &d.file == n)).collect() } else { Vec::new() };
    if f.mods.is_empty() && f.direct_mods.is_empty() && stale.is_empty() {
        return Ok(());
    }
    let task = ctx.task_for(f.name.clone(), &inst.id);
    let mut direct_ok = true;
    for d in &f.direct_mods {
        let same = index.get(Kind::Mods, &d.file).is_some_and(|m| m.project_id == servers::DIRECT && m.version_id.eq_ignore_ascii_case(&d.sha1));
        if same && (mods_dir.join(&d.file).exists() || mods_dir.join(format!("{}.disabled", d.file)).exists()) {
            continue;
        }
        let dl = crate::net::Dl::new(d.url.clone(), mods_dir.join(&d.file), Some(d.sha1.clone()), None);
        match crate::net::download(&ctx.http, &dl, Some(&task)).await {
            Ok(()) => {
                let meta = content::Meta { project_id: servers::DIRECT.into(), version_id: d.sha1.clone(), version_number: d.sha1[..8].into(), title: d.file.clone(), ..Default::default() };
                let _ = content::Index::update(&ctx.paths, &inst.id, |i| i.set(Kind::Mods, &d.file, meta));
            }
            Err(Error::Cancelled) => {
                direct_ok = false;
                break;
            }
            // Сайт недоступний: граємо з тим, що є, наступний запуск спробує знову.
            Err(_) => direct_ok = false,
        }
    }
    // Старі прибираємо лише після нових: невдале завантаження не лишає гравця без мода.
    if direct_ok {
        for name in stale {
            for file in [name.clone(), format!("{name}.disabled")] {
                if mods_dir.join(&file).exists() {
                    let _ = content::remove(&ctx.paths, &inst.id, Kind::Mods, &file);
                }
            }
        }
    }
    for slug in &f.mods {
        // Без модів (голосовий чат) грати однаково можна, тому помилку не блокуємо.
        match modrinth::project(ctx, slug).await {
            Ok(p) => {
                let pid = p["id"].as_str().unwrap_or("").to_string();
                let index = content::Index::load(&ctx.paths, &inst.id);
                let present = index.files_of(&pid).iter().any(|name| mods_dir.join(name).exists() || mods_dir.join(format!("{name}.disabled")).exists());
                if !present || modrinth_outdated(ctx, inst, &pid).await {
                    let _ = modrinth::install(ctx, inst, &pid, None, &task).await;
                }
            }
            // Modrinth недоступний: решту модів не чекаємо, граємо з тим, що є.
            Err(Error::Net(_)) => break,
            Err(_) => {}
        }
    }
    // Скасували встановлення модів: гру не запускаємо.
    let r = task.check();
    task.finish(&r);
    r
}

/// Чи підходить встановлена версія мода поточній версії гри збірки.
async fn modrinth_outdated(ctx: &Ctx, inst: &Instance, project_id: &str) -> bool {
    let index = content::Index::load(&ctx.paths, &inst.id);
    let files = index.files_of(project_id);
    let Some(file) = files.first() else { return true };
    let Some(meta) = index.get(Kind::Mods, file) else { return true };
    match modrinth::version(ctx, &meta.version_id).await {
        Ok(v) => !v["game_versions"].as_array().is_some_and(|a| a.iter().any(|g| g == inst.mc_version.as_str())),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------- вміст збірки

#[tauri::command]
pub async fn content_list(state: S<'_>, id: String, kind: String) -> Result<Vec<content::Item>> {
    let kind = Kind::parse(&kind)?;
    let paths = inst_paths(&state, &id)?;
    Ok(tokio::task::spawn_blocking(move || content::list(&paths, &id, kind)).await.unwrap_or_default())
}

#[tauri::command]
pub async fn content_toggle(state: S<'_>, id: String, kind: String, file: String) -> Result<String> {
    content::toggle(&inst_paths(&state, &id)?, &id, Kind::parse(&kind)?, &file)
}

#[tauri::command]
pub async fn content_remove(state: S<'_>, id: String, kind: String, file: String) -> Result<()> {
    content::remove(&inst_paths(&state, &id)?, &id, Kind::parse(&kind)?, &file)
}

#[tauri::command]
pub async fn content_add(state: S<'_>, id: String, kind: String, files: Vec<String>) -> Result<usize> {
    let files: Vec<PathBuf> = files.into_iter().map(PathBuf::from).collect();
    content::add_files(&inst_paths(&state, &id)?, &id, Kind::parse(&kind)?, &files)
}

/// Дізнається на Modrinth, що за файли лежать у збірці (назви, іконки). Потрібно для доданих вручну.
#[tauri::command]
pub async fn content_identify(state: S<'_>, id: String, kind: String) -> Result<Vec<content::Item>> {
    let ctx = state.ctx();
    let kind = Kind::parse(&kind)?;
    instances::get(&ctx.paths, &id)?;
    let items = content::list(&ctx.paths, &id, kind);
    let unknown: Vec<String> = items.iter().filter(|i| i.project_id.is_none() && !i.is_dir).map(|i| i.file.clone()).collect();
    if unknown.is_empty() {
        return Ok(items);
    }
    let paths = ctx.paths.clone();
    let id2 = id.clone();
    let by_hash = tokio::task::spawn_blocking(move || content::hashes(&paths, &id2, kind, &unknown)).await.unwrap_or_default();
    let found = modrinth::identify(&ctx, &by_hash.keys().cloned().collect::<Vec<_>>()).await?;
    content::Index::update(&ctx.paths, &id, |index| {
        for (hash, (v, p)) in found {
            if let Some(file) = by_hash.get(&hash) {
                index.set(
                    kind,
                    file,
                    content::Meta {
                        project_id: p["id"].as_str().unwrap_or("").into(),
                        version_id: v["id"].as_str().unwrap_or("").into(),
                        version_number: v["version_number"].as_str().unwrap_or("").into(),
                        title: p["title"].as_str().unwrap_or("").into(),
                        icon_url: p["icon_url"].as_str().map(str::to_string),
                        author: None,
                    },
                );
            }
        }
    })?;
    Ok(content::list(&ctx.paths, &id, kind))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    file: String,
    version_id: String,
    version_number: String,
    project_id: String,
}

#[tauri::command]
pub async fn content_updates(state: S<'_>, id: String, kind: String) -> Result<Vec<Update>> {
    let ctx = state.ctx();
    let kind = Kind::parse(&kind)?;
    let inst = instances::get(&ctx.paths, &id)?;
    let items = content::list(&ctx.paths, &id, kind);
    let files: Vec<String> = items.iter().filter(|i| !i.is_dir).map(|i| i.file.clone()).collect();
    let paths = ctx.paths.clone();
    let id2 = id.clone();
    let by_hash = tokio::task::spawn_blocking(move || content::hashes(&paths, &id2, kind, &files)).await.unwrap_or_default();
    let latest = modrinth::updates(&ctx, &by_hash.keys().cloned().collect::<Vec<_>>(), &inst, kind).await?;
    let index = content::Index::load(&ctx.paths, &id);
    let mut out = Vec::new();
    for (hash, v) in latest {
        let Some(file) = by_hash.get(&hash) else { continue };
        let new_id = v["id"].as_str().unwrap_or("");
        // Файл уже цієї версії (хеш збігся з одним із файлів нової версії).
        let same = v["files"].as_array().is_some_and(|fs| fs.iter().any(|f| f["hashes"]["sha1"] == hash.as_str()));
        if same || index.get(kind, file).is_some_and(|m| m.version_id == new_id) {
            continue;
        }
        out.push(Update {
            file: file.clone(),
            version_id: new_id.into(),
            version_number: v["version_number"].as_str().unwrap_or("").into(),
            project_id: v["project_id"].as_str().unwrap_or("").into(),
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn content_update(state: S<'_>, id: String, kind: String, file: String, project_id: String, version_id: String) -> Result<()> {
    let ctx = state.ctx();
    let kind = Kind::parse(&kind)?;
    let inst = instances::get(&ctx.paths, &id)?;
    // Гра тримає jar відкритим: старий файл не видалився б і мод був би у двох версіях.
    if launch::get(&id).is_some() {
        return Err(err("game_running", "закрийте гру, щоб змінити версію"));
    }
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = async {
        let installed = modrinth::install(&ctx, &inst, &project_id, Some(&version_id), &task).await?;
        let disabled = file.ends_with(".disabled");
        if !installed.iter().any(|i| i.file == file.trim_end_matches(".disabled")) {
            let _ = content::remove(&ctx.paths, &id, kind, &file);
        }
        // Вимкнений мод лишається вимкненим і після оновлення.
        if disabled {
            if let Some(new) = installed.iter().find(|i| i.project_id == project_id) {
                content::toggle(&ctx.paths, &id, kind, &new.file)?;
            }
        }
        Ok(())
    }
    .await;
    task.finish(&r);
    r
}

#[tauri::command]
pub async fn worlds_list(state: S<'_>, id: String) -> Result<Vec<content::World>> {
    let paths = inst_paths(&state, &id)?;
    Ok(tokio::task::spawn_blocking(move || content::worlds(&paths, &id)).await.unwrap_or_default())
}

#[tauri::command]
pub async fn screenshots_list(state: S<'_>, id: String) -> Result<Vec<content::Shot>> {
    Ok(content::screenshots(&inst_paths(&state, &id)?, &id))
}

/// Видалення світу чи скріншота в кошик.
#[tauri::command]
pub async fn game_file_trash(state: S<'_>, id: String, rel: String) -> Result<()> {
    if rel.trim().is_empty() {
        return Err(err("invalid", "порожній шлях"));
    }
    let p = content::game_path(&inst_paths(&state, &id)?, &id, &rel)?;
    trash::delete(&p).map_err(|e| err("io", e.to_string()))
}

// ---------------------------------------------------------------- Modrinth

#[tauri::command]
pub async fn mr_search(state: S<'_>, params: modrinth::SearchParams) -> Result<Value> {
    modrinth::search(&state.ctx(), &params).await
}

#[tauri::command]
pub async fn mr_project(state: S<'_>, id: String) -> Result<Value> {
    modrinth::project(&state.ctx(), &id).await
}

#[tauri::command]
pub async fn mr_versions(state: S<'_>, id: String, loaders: Vec<String>, game_versions: Vec<String>) -> Result<Vec<Value>> {
    modrinth::project_versions(&state.ctx(), &id, &loaders, &game_versions).await
}

#[tauri::command]
pub async fn mr_install(state: S<'_>, instance_id: String, project_id: String, version_id: Option<String>) -> Result<Vec<modrinth::Installed>> {
    let ctx = state.ctx();
    let inst = instances::get(&ctx.paths, &instance_id)?;
    // Як у content_update: стару версію мода, яку тримає гра, не видалити, і їх стало б дві.
    if launch::get(&instance_id).is_some() {
        return Err(err("game_running", "закрийте гру, щоб встановити вміст"));
    }
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = modrinth::install(&ctx, &inst, &project_id, version_id.as_deref(), &task).await;
    task.finish(&r);
    r
}

#[tauri::command]
pub async fn mr_install_modpack(state: S<'_>, version_id: String, title: String) -> Result<Instance> {
    let ctx = state.ctx();
    let task = ctx.task(title);
    let r = modrinth::install_modpack(&ctx, &version_id, &task).await;
    task.finish(&r);
    if let Ok(inst) = &r {
        seed_servers(&state, inst).await;
    }
    state.app.emit("instances-changed", ()).ok();
    r
}

#[tauri::command]
pub async fn mrpack_import(state: S<'_>, path: String) -> Result<Instance> {
    let ctx = state.ctx();
    let name = PathBuf::from(&path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let task = ctx.task(name);
    let r = modrinth::import_mrpack(&ctx, &PathBuf::from(&path), None, &task).await;
    task.finish(&r);
    state.app.emit("instances-changed", ()).ok();
    r
}

// ---------------------------------------------------------------- акаунти

#[tauri::command]
pub async fn accounts_list(state: S<'_>) -> Result<Value> {
    let all = state.accounts.lock().await;
    let list: Vec<AccountView> = all.iter().map(Account::view).collect();
    drop(all);
    let sel = state.settings().selected_account;
    let selected = list.iter().find(|a| Some(&a.id) == sel.as_ref()).or(list.first()).map(|a| a.id.clone());
    Ok(json!({ "accounts": list, "selected": selected, "msAvailable": !state.settings().client_id().is_empty() }))
}

async fn upsert(state: &AppState, acc: Account) -> Result<AccountView> {
    let mut list = state.accounts.lock().await;
    list.retain(|a| a.id != acc.id);
    list.push(acc.clone());
    accounts::save(&list)?;
    drop(list);
    state.update_settings(|s| s.selected_account = Some(acc.id.clone()))?;
    state.app.emit("accounts-changed", ()).ok();
    Ok(acc.view())
}

#[tauri::command]
pub async fn account_add_offline(state: S<'_>, name: String) -> Result<AccountView> {
    upsert(&state, accounts::offline(&name)?).await
}

#[tauri::command]
pub async fn account_select(state: S<'_>, id: String) -> Result<()> {
    state.update_settings(|s| s.selected_account = Some(id))?;
    state.app.emit("accounts-changed", ()).ok();
    Ok(())
}

#[tauri::command]
pub async fn account_remove(state: S<'_>, id: String) -> Result<()> {
    let mut list = state.accounts.lock().await;
    list.retain(|a| a.id != id);
    accounts::save(&list)?;
    drop(list);
    if state.settings().selected_account.as_deref() == Some(&id) {
        state.update_settings(|s| s.selected_account = None)?;
    }
    state.app.emit("accounts-changed", ()).ok();
    Ok(())
}

/// Вхід Microsoft у вікні з офіційною сторінкою входу. Код перехоплюється з переадресації.
#[tauri::command]
pub async fn account_login_ms(state: S<'_>) -> Result<AccountView> {
    let client_id = state.settings().client_id();
    if client_id.is_empty() {
        return Err(err("ms_no_client_id", "не вказано Client ID застосунку Azure"));
    }
    let pkce = accounts::authorize_url(&client_id, &state.settings().language);
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<String>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let send = {
        let tx = tx.clone();
        move |r: Result<String>| {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(r);
            }
        }
    };
    if let Some(old) = state.app.get_webview_window("ms-login") {
        let _ = old.close();
    }
    let url: url::Url = pkce.url.parse().map_err(|_| err("invalid", "URL входу"))?;
    let nav_send = send.clone();
    let mut builder = WebviewWindowBuilder::new(&state.app, "ms-login", WebviewUrl::External(url))
        .title("Вхід у Microsoft")
        .inner_size(520.0, 700.0)
        .resizable(false)
        .center()
        .focused(true);
    #[cfg(windows)]
    {
        builder = builder.additional_browser_args(&state.browser_args);
    }
    // Вікно входу тримається над лаунчером, а не губиться за ним.
    if let Some(main) = state.app.get_webview_window("main") {
        builder = builder.parent(&main).map_err(|e| err("window", e.to_string()))?;
    }
    let win = builder
        .on_navigation(move |u| {
            if u.as_str().starts_with(accounts::MS_REDIRECT) {
                let q: HashMap<String, String> = u.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
                match (q.get("code"), q.get("error")) {
                    (Some(code), _) => nav_send(Ok(code.clone())),
                    (None, Some(e)) if e == "access_denied" => nav_send(Err(Error::Cancelled)),
                    (None, e) => nav_send(Err(err("ms_oauth", format!("{} {}", e.cloned().unwrap_or_default(), q.get("error_description").cloned().unwrap_or_default())))),
                }
                return false;
            }
            true
        })
        .build()
        .map_err(|e| err("window", e.to_string()))?;
    let close_send = send.clone();
    win.on_window_event(move |e| {
        if matches!(e, tauri::WindowEvent::Destroyed) {
            close_send(Err(Error::Cancelled));
        }
    });
    let code = match tokio::time::timeout(std::time::Duration::from_secs(600), rx).await {
        Ok(r) => r.map_err(|_| Error::Cancelled)?,
        Err(_) => {
            let _ = win.close();
            return Err(Error::Cancelled);
        }
    };
    let _ = win.close();
    let acc = accounts::login_with_code(&state.http, &client_id, &code?, &pkce.verifier).await?;
    upsert(&state, acc).await
}

async fn ms_token(state: &AppState, id: &str) -> Result<String> {
    let client_id = state.settings().client_id();
    let mut list = state.accounts.lock().await;
    let acc = list.iter_mut().find(|a| a.id == id).ok_or_else(|| err("no_account", "акаунт не знайдено"))?;
    if accounts::ensure_fresh(&state.http, &client_id, acc).await? {
        let snapshot = list.clone();
        accounts::save(&snapshot)?;
    }
    let list = &*list;
    list.iter().find(|a| a.id == id).and_then(|a| a.ms.as_ref()).map(|m| m.access_token.clone()).ok_or_else(|| err("invalid", "це не акаунт Microsoft"))
}

/// Скін і плащі акаунта для 3D-перегляду.
#[tauri::command]
pub async fn account_skin(state: S<'_>, id: String) -> Result<Value> {
    let acc = state.accounts.lock().await.iter().find(|a| a.id == id).cloned().ok_or_else(|| err("no_account", "акаунт не знайдено"))?;
    let http = &state.http;
    if acc.kind == "microsoft" {
        let token = ms_token(&state, &id).await?;
        let p = accounts::profile(http, &token).await?;
        let skin = p.skins.iter().find(|s| s.state == "ACTIVE").or(p.skins.first());
        let skin_url = match skin {
            Some(s) => Some(skins::data_url(http, &s.url).await?),
            None => None,
        };
        let mut capes = Vec::new();
        for c in &p.capes {
            capes.push(json!({ "id": c.id, "alias": c.alias, "active": c.state == "ACTIVE", "url": skins::data_url(http, &c.url).await.ok() }));
        }
        return Ok(json!({
            "skin": skin_url,
            "url": skin.map(|s| s.url.clone()),
            "slim": skin.and_then(|s| s.variant.as_deref()).is_some_and(|v| v.eq_ignore_ascii_case("slim")),
            "capes": capes,
            "source": "microsoft",
        }));
    }
    if let Ok(Some((url, slim))) = accounts::skin_by_name(http, &acc.name).await {
        if let Ok(data) = skins::data_url(http, &url).await {
            return Ok(json!({ "skin": data, "slim": slim, "capes": [], "source": "mojang_name" }));
        }
    }
    let paths = state.ctx().paths;
    let local = tokio::task::spawn_blocking(move || skins::default_skin(&paths)).await.ok().flatten();
    Ok(json!({ "skin": local.map(|b| skins::png_url(&b)), "slim": false, "capes": [], "source": "default" }))
}

#[tauri::command]
pub async fn cape_set(state: S<'_>, id: String, cape_id: Option<String>) -> Result<()> {
    let token = ms_token(&state, &id).await?;
    accounts::set_cape(&state.http, &token, cape_id.as_deref()).await
}

// ---------------------------------------------------------------- скіни

#[tauri::command]
pub async fn skins_list(state: S<'_>) -> Result<Value> {
    let paths = state.ctx().paths;
    let (skins, defaults) = tokio::task::spawn_blocking(move || (skinlib::list(), skinlib::defaults(&paths))).await.map_err(|e| err("io", e.to_string()))?;
    Ok(json!({ "skins": skins, "defaults": defaults, "applied": skinlib::applied() }))
}

#[tauri::command]
pub async fn skin_add_file(path: String) -> Result<skinlib::SkinView> {
    let p = PathBuf::from(&path);
    if std::fs::metadata(&p)?.len() > 1024 * 1024 {
        return Err(err("invalid_skin", "файл завеликий для скіна"));
    }
    let bytes = std::fs::read(&p)?;
    let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    skinlib::add(&bytes, &name, None, "file")
}

#[tauri::command]
pub async fn skin_add_nick(state: S<'_>, nick: String) -> Result<skinlib::SkinView> {
    let nick = accounts::validate_nick(&nick)?;
    let (url, slim) = accounts::skin_by_name(&state.http, &nick).await?.ok_or_else(|| err("skin_not_found", format!("у Mojang немає гравця {nick}")))?;
    let bytes = crate::net::get_bytes(&state.http, &url).await?;
    skinlib::add(&bytes, &nick, Some(slim), &format!("nick:{nick}"))
}

/// Зберегти поточний скін акаунта в бібліотеку (щоб можна було до нього повернутись).
#[tauri::command]
pub async fn skin_save_current(state: S<'_>, id: String) -> Result<skinlib::SkinView> {
    let info = account_skin(state.clone(), id.clone()).await?;
    let data = info["skin"].as_str().ok_or_else(|| err("skin_not_found", "у акаунта немає скіна"))?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim_start_matches("data:image/png;base64,")).map_err(|e| err("invalid_skin", e.to_string()))?;
    let name = state.accounts.lock().await.iter().find(|a| a.id == id).map(|a| a.name.clone()).unwrap_or_default();
    let view = skinlib::add(&bytes, &name, info["slim"].as_bool(), "account")?;
    if let Some(url) = info["url"].as_str() {
        skinlib::set_applied(&id, &view.skin.id, url)?;
    }
    Ok(view)
}

fn png_from_data_url(data: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim_start_matches("data:image/png;base64,")).map_err(|e| err("invalid_skin", e.to_string()))?;
    if bytes.len() > 1024 * 1024 {
        return Err(err("invalid_skin", "файл завеликий для скіна"));
    }
    Ok(bytes)
}

/// Зберегти скін із редактора. `replace` це скін бібліотеки, який редагували: його замінює новий.
#[tauri::command]
pub async fn skin_save_png(data: String, name: String, slim: bool, replace: Option<String>) -> Result<skinlib::SkinView> {
    let view = skinlib::add(&png_from_data_url(&data)?, &name, Some(slim), "editor")?;
    // Той самий вміст дає той самий id, інакше прибираємо стару версію.
    skinlib::update(&view.skin.id, Some(name), Some(slim))?;
    if let Some(old) = replace.filter(|o| *o != view.skin.id) {
        skinlib::remove(&old)?;
    }
    Ok(view)
}

#[tauri::command]
pub async fn skin_export(path: String, data: String) -> Result<()> {
    // Лише справжній скін і лише у .png: команда не має бути способом записати будь-який файл.
    let bytes = png_from_data_url(&data)?;
    skinlib::inspect(&bytes)?;
    if !path.to_ascii_lowercase().ends_with(".png") {
        return Err(err("invalid_skin", "скін зберігається у файл .png"));
    }
    std::fs::write(&path, bytes)?;
    Ok(())
}

#[tauri::command]
pub async fn skin_update(id: String, name: Option<String>, slim: Option<bool>) -> Result<()> {
    skinlib::update(&id, name, slim)
}

#[tauri::command]
pub async fn skin_remove(id: String) -> Result<()> {
    skinlib::remove(&id)
}

/// Застосувати скін з бібліотеки (або стандартний) до акаунта Microsoft.
#[tauri::command]
pub async fn skin_apply(state: S<'_>, account_id: String, skin_id: String, slim: bool) -> Result<()> {
    let bytes = if skin_id.starts_with("default:") {
        let paths = state.ctx().paths;
        let sid = skin_id.clone();
        tokio::task::spawn_blocking(move || skinlib::default_bytes(&paths, &sid)).await.map_err(|e| err("io", e.to_string()))??
    } else {
        skinlib::bytes_of(&skin_id)?
    };
    let token = ms_token(&state, &account_id).await?;
    let profile = accounts::upload_skin(&state.http, &token, bytes, slim).await?;
    if let Some(active) = profile.skins.iter().find(|s| s.state == "ACTIVE") {
        skinlib::set_applied(&account_id, &skin_id, &active.url)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- перехід з інших лаунчерів

#[tauri::command]
pub async fn mcdir_scan(path: Option<String>) -> Result<crate::migrate::Scan> {
    Ok(tokio::task::spawn_blocking(move || crate::migrate::scan(path.as_deref())).await.map_err(|e| err("io", e.to_string()))?)
}

#[tauri::command]
pub async fn mcdir_import(state: S<'_>, path: String, spec: NewInstance, what: crate::migrate::What) -> Result<Instance> {
    let ctx = state.ctx();
    let inst = instances::create(&ctx.paths, spec)?;
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let dest = ctx.paths.game_dir(&inst.id);
    let task2 = task.clone();
    let r = tokio::task::spawn_blocking(move || crate::migrate::copy_into(&PathBuf::from(path), &dest, &what, &task2))
        .await
        .map_err(|e| err("io", e.to_string()))
        .and_then(|r| r);
    task.finish(&r);
    if let Err(e) = r {
        let _ = std::fs::remove_dir_all(ctx.paths.instance_dir(&inst.id));
        return Err(e);
    }
    seed_servers(&state, &inst).await;
    state.app.emit("instances-changed", ()).ok();
    Ok(inst)
}

// ---------------------------------------------------------------- новини

#[tauri::command]
pub async fn news_list(state: S<'_>) -> Result<Vec<news::Entry>> {
    news::patch_notes(&state.ctx()).await
}


// ---------------------------------------------------------------- ЛІЯ ID і друзі

/// Вхід (або реєстрація) у ЛІЯ ID, акаунт лаунчера, окремий від ігрових акаунтів.
#[tauri::command]
pub async fn lia_login(state: S<'_>, name: String, password: String, email: Option<String>) -> Result<Value> {
    let s = crate::lia::login(&state.http, &name, &password, email.as_deref()).await?;
    crate::lia::set_session(Some(&s))?;
    state.app.emit("lia-session", ()).ok();
    Ok(json!({ "name": s.name }))
}

#[tauri::command]
pub async fn lia_logout(state: S<'_>) -> Result<()> {
    if let Some(s) = crate::lia::session() {
        // Відкликати токен на сервері не обов'язково, якщо мережі немає.
        let _ = crate::lia::call(&state.http, reqwest::Method::POST, "/api/logout", Some(&s.token), None).await;
    }
    crate::lia::set_session(None)?;
    state.app.emit("lia-session", ()).ok();
    Ok(())
}

fn lia_token() -> Result<String> {
    crate::lia::session().map(|s| s.token).ok_or_else(|| err("lia_none", "увійдіть у ЛІЯ ID"))
}

async fn lia_call(state: &AppState, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
    let r = crate::lia::call(&state.http, method, path, Some(&lia_token()?), body).await;
    // Токен відкликано (вийшли на іншому ПК, змінили пароль), тож сесія тут більше не дійсна.
    if matches!(&r, Err(Error::Coded { code: "lia_auth", .. })) {
        let _ = crate::lia::set_session(None);
        state.app.emit("lia-session", ()).ok();
    }
    r
}

/// Сесія ЛІЯ ID для інтерфейсу (WebSocket статусів). `null`, якщо не увійшли.
#[tauri::command]
pub async fn lia_session() -> Result<Value> {
    Ok(match crate::lia::session() {
        Some(s) => json!({ "api": crate::lia::api(), "token": s.token, "name": s.name }),
        None => Value::Null,
    })
}

/// Запит до API ЛІЇ від імені акаунта ЛІЯ ID (лише /api/…).
#[tauri::command]
pub async fn lia_request(state: S<'_>, method: String, path: String, body: Option<Value>) -> Result<Value> {
    if !path.starts_with("/api/") || path.contains("..") {
        return Err(err("invalid", "недозволений шлях"));
    }
    let m = match method.as_str() {
        "GET" => reqwest::Method::GET,
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "DELETE" => reqwest::Method::DELETE,
        _ => return Err(err("invalid", "метод")),
    };
    let delete_me = m == reqwest::Method::DELETE && path == "/api/me";
    let r = lia_call(&state, m, &path, body).await?;
    // Акаунт видалено, на цьому ПК більше нема куди входити.
    if delete_me {
        crate::lia::set_session(None)?;
        state.app.emit("lia-session", ()).ok();
    }
    Ok(r)
}

/// Запити без входу: відновлення пароля.
#[tauri::command]
pub async fn lia_public(state: S<'_>, path: String, body: Value) -> Result<Value> {
    if !matches!(path.as_str(), "/api/password/forgot" | "/api/password/reset") {
        return Err(err("invalid", "недозволений шлях"));
    }
    crate::lia::call(&state.http, reqwest::Method::POST, &path, None, Some(body)).await
}

fn valid_pack_id(id: &str) -> Result<()> {
    if id.len() == 12 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(err("invalid", "ідентифікатор збірки"))
    }
}

/// Що є в теці збірки і звідки кожен файл отримає гравець: для вікна публікації.
#[tauri::command]
pub async fn lia_publish_plan(state: S<'_>, instance_id: String) -> Result<crate::packs::Plan> {
    let ctx = state.ctx();
    let inst = instances::get(&ctx.paths, &instance_id)?;
    // Токен до задачі: інакше без сесії задача назавжди лишилась би «в процесі».
    let token = lia_token()?;
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = crate::packs::plan(&ctx, &inst, &token, &task).await;
    task.finish(&r);
    r
}

/// Опублікувати збірку друзям (або випустити нову версію вже опублікованої `pack_id`).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn lia_publish(
    state: S<'_>,
    instance_id: String,
    visibility: String,
    description: String,
    pack_id: Option<String>,
    selection: crate::packs::Selection,
    share_options: bool,
) -> Result<Value> {
    if let Some(id) = &pack_id {
        valid_pack_id(id)?;
    }
    let ctx = state.ctx();
    let inst = instances::get(&ctx.paths, &instance_id)?;
    let token = lia_token()?;
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = crate::packs::publish(&ctx, &inst, &token, &visibility, &description, pack_id, selection, share_options, &task).await;
    task.finish(&r);
    r
}

/// Автор збірки (для підпису версії в списку збірок).
async fn pack_owner(state: &AppState, id: &str) -> Result<String> {
    valid_pack_id(id)?;
    let meta = lia_call(state, reqwest::Method::GET, &format!("/api/packs/{id}"), None).await?;
    Ok(meta["owner"].as_str().unwrap_or("").to_string())
}

/// Встановити збірку друга як нову збірку.
#[tauri::command]
pub async fn lia_install_pack(state: S<'_>, pack_id: String) -> Result<Instance> {
    let ctx = state.ctx();
    let owner = pack_owner(&state, &pack_id).await?;
    let token = lia_token()?;
    let task = ctx.task(owner.clone());
    let r = crate::packs::install(&ctx, &token, &pack_id, &owner, &task).await;
    task.finish(&r);
    state.app.emit("instances-changed", ()).ok();
    r
}

/// Оновити збірку, встановлену зі збірки друга: качаються лише змінені файли, світи й налаштування лишаються.
#[tauri::command]
pub async fn lia_update_pack(state: S<'_>, instance_id: String) -> Result<Instance> {
    let ctx = state.ctx();
    // Поки файли міняються, збірку не запустити й не видалити.
    let _busy = Busy::new(&state.preparing, &instance_id)?;
    let mut inst = instances::get(&ctx.paths, &instance_id)?;
    let pack = crate::lia::pack_of(&inst).ok_or_else(|| err("invalid", "ця збірка не з ЛІЇ"))?;
    if launch::get(&instance_id).is_some() {
        return Err(err("already_running", "закрийте гру перед оновленням"));
    }
    let owner = pack_owner(&state, &pack).await?;
    let token = lia_token()?;
    let task = ctx.task_for(inst.name.clone(), &inst.id);
    let r = crate::packs::update(&ctx, &token, &mut inst, &owner, &task).await;
    task.finish(&r);
    state.app.emit("instances-changed", ()).ok();
    r.map(|_| inst)
}

/// Відкрити LAN-світ запущеної збірки друзям через ретранслятор ЛІЇ.
#[tauri::command]
pub async fn lia_share_world(state: S<'_>, instance_id: String, port: u16) -> Result<Value> {
    let token = lia_token()?;
    let app = state.app.clone();
    let id = instance_id.clone();
    let ticket = crate::lia::relay_ticket(&state.http, &token).await?;
    let (code, address) = crate::lia::share(&instance_id, &ticket, port, move || {
        app.emit("lia-share-ended", json!({ "instanceId": id })).ok();
    })
    .await?;
    // Гра закрилась, поки відкривали світ: її on_exit уже відпрацював, тож закриваємо світ тут.
    if launch::get(&instance_id).is_none() {
        crate::lia::unshare(&instance_id);
        return Err(Error::Cancelled);
    }
    // Без входу через ЛІЮ світ перевіряє гостей через Mojang, і піратам туди не зайти.
    Ok(json!({ "code": code, "address": address, "licensedOnly": !crate::lia::is_lia_game(&instance_id) }))
}

#[tauri::command]
pub async fn lia_unshare(instance_id: String) -> Result<()> {
    crate::lia::unshare(&instance_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_guard() {
        let set = Mutex::new(HashSet::new());
        let b = Busy::new(&set, "a").unwrap();
        assert!(Busy::new(&set, "a").is_err());
        assert!(Busy::new(&set, "b").is_ok());
        drop(b);
        assert!(Busy::new(&set, "a").is_ok());
        assert!(set.lock().unwrap().is_empty());
    }

    /// Мод за посиланням з бойового shotam.today/launcher.json: ставиться, вдруге не качається,
    /// зникає зі збірки, коли його прибрали зі списку. Мережа, тому вручну:
    ///   cargo test --lib featured_direct_mods -- --ignored
    #[tokio::test]
    #[ignore]
    async fn featured_direct_mods() {
        let root = std::env::temp_dir().join(format!("lia-direct-test-{}", std::process::id()));
        let ctx = Ctx { paths: Paths::new(root.clone()), http: crate::net::client(), emit: Arc::new(|_, _| {}), concurrency: 4 };
        let mut f = servers::featured(&ctx).await;
        assert!(!f.direct_mods.is_empty(), "на сайті немає directMods (або launcher.json не пройшов valid)");
        // Лише моди за посиланням: Modrinth тут не потрібен.
        f.mods.clear();
        f.remove_mods.clear();
        let inst = instances::create(&ctx.paths, NewInstance { name: "Shotam".into(), mc_version: f.mc_version.clone(), loader: f.loader.clone(), loader_version: None, icon: None }).unwrap();
        let jar = ctx.paths.game_dir(&inst.id).join("mods").join(&f.direct_mods[0].file);
        sync_featured_mods(&ctx, &inst, &f).await.unwrap();
        let bytes = std::fs::read(&jar).expect("мод не встановився");
        assert!(bytes.starts_with(b"PK"), "замість jar прийшло щось інше");
        let modified = std::fs::metadata(&jar).unwrap().modified().unwrap();
        sync_featured_mods(&ctx, &inst, &f).await.unwrap();
        assert_eq!(std::fs::metadata(&jar).unwrap().modified().unwrap(), modified, "качав удруге");
        // Сайт недоступний (вбудований список): мод лишається.
        let offline = servers::Featured { mods: vec![], remove_mods: vec![], ..servers::builtin() };
        sync_featured_mods(&ctx, &inst, &offline).await.unwrap();
        assert!(jar.exists(), "збій сайту прибрав мод");
        // Нова версія не завантажилась: стара лишається.
        let broken = servers::DirectMod { file: "shotam-9.9.9.jar".into(), url: "https://shotam.today/mod/nope-9.9.9.jar".into(), sha1: "0".repeat(40) };
        let bump = servers::Featured { direct_mods: vec![broken], ..f.clone() };
        sync_featured_mods(&ctx, &inst, &bump).await.unwrap();
        assert!(jar.exists(), "стару версію прибрано, хоч нова не завантажилась");
        f.direct_mods.clear();
        sync_featured_mods(&ctx, &inst, &f).await.unwrap();
        assert!(!jar.exists(), "мод, якого нема в списку, лишився");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn instance_edits_and_ids() {
        let root = std::env::temp_dir().join(format!("lia-app-test-{}", std::process::id()));
        let paths = Paths::new(root.clone());
        let inst = instances::create(&paths, NewInstance { name: "Тест".into(), mc_version: "1.21.4".into(), loader: "vanilla".into(), loader_version: None, icon: None }).unwrap();
        // Поки гра готувалась до запуску, збірку перейменували. Запуск не має повернути стару назву.
        let mut renamed = instances::get(&paths, &inst.id).unwrap();
        renamed.name = "Нова".into();
        instances::save(&paths, &renamed).unwrap();
        edit_instance(&paths, &inst.id, |i| i.last_played = Some(5)).unwrap();
        let i = instances::get(&paths, &inst.id).unwrap();
        assert_eq!((i.name.as_str(), i.last_played), ("Нова", Some(5)));
        // id з інтерфейсу не виводить за instances/ (у чужу .minecraft).
        for bad in ["..", "../..", "..\\..", "C:\\Users", "/etc", "a/../..", ""] {
            assert!(instances::get(&paths, bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
