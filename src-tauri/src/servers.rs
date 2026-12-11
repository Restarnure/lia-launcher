//! Опитування сервера за протоколом Server List Ping (онлайн, MOTD, іконка, пінг)
//! і налаштування закріпленого сервера (Shotam).
use crate::ctx::Ctx;
use crate::error::{err, Result};
use crate::instances::LOADERS;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn varint(mut v: i32, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v = ((v as u32) >> 7) as i32;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

async fn read_varint(s: &mut TcpStream) -> Result<i32> {
    let mut v: i32 = 0;
    for i in 0..5 {
        let b = s.read_u8().await?;
        v |= ((b & 0x7f) as i32) << (7 * i);
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(err("ping", "завеликий VarInt"))
}

fn packet(id: i32, body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::new();
    varint(id, &mut inner);
    inner.extend_from_slice(body);
    let mut out = Vec::new();
    varint(inner.len() as i32, &mut out);
    out.extend(inner);
    out
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub online: i64,
    pub max: i64,
    pub version: String,
    pub motd: serde_json::Value,
    pub favicon: Option<String>,
    pub latency_ms: u64,
    pub players: Vec<String>,
}

async fn ping_inner(host: &str, port: u16) -> Result<Status> {
    let mut s = TcpStream::connect((host, port)).await?;
    s.set_nodelay(true)?;
    let mut hs = Vec::new();
    varint(767, &mut hs);
    varint(host.len() as i32, &mut hs);
    hs.extend_from_slice(host.as_bytes());
    hs.extend_from_slice(&port.to_be_bytes());
    varint(1, &mut hs);
    s.write_all(&packet(0, &hs)).await?;
    s.write_all(&packet(0, &[])).await?;

    let _len = read_varint(&mut s).await?;
    let _id = read_varint(&mut s).await?;
    let n = read_varint(&mut s).await?;
    if !(0..=1 << 21).contains(&n) {
        return Err(err("ping", "некоректна відповідь сервера"));
    }
    let mut buf = vec![0u8; n as usize];
    s.read_exact(&mut buf).await?;
    let v: serde_json::Value = serde_json::from_slice(&buf)?;

    let t = Instant::now();
    s.write_all(&packet(1, &1234i64.to_be_bytes())).await?;
    let latency = match tokio::time::timeout(Duration::from_secs(2), async {
        read_varint(&mut s).await?;
        read_varint(&mut s).await?;
        s.read_i64().await?;
        Ok::<_, crate::error::Error>(())
    })
    .await
    {
        Ok(Ok(())) => t.elapsed().as_millis() as u64,
        _ => 0,
    };
    Ok(Status {
        online: v["players"]["online"].as_i64().unwrap_or(0),
        max: v["players"]["max"].as_i64().unwrap_or(0),
        version: v["version"]["name"].as_str().unwrap_or("").to_string(),
        motd: v["description"].clone(),
        favicon: v["favicon"].as_str().filter(|f| f.starts_with("data:image/png;base64,")).map(str::to_string),
        latency_ms: latency,
        players: v["players"]["sample"].as_array().map(|a| a.iter().filter_map(|p| p["name"].as_str().map(str::to_string)).collect()).unwrap_or_default(),
    })
}

pub async fn ping(host: &str, port: u16) -> Result<Status> {
    match tokio::time::timeout(Duration::from_secs(6), ping_inner(host, port)).await {
        Ok(r) => r,
        Err(_) => Err(err("ping_timeout", format!("{host}:{port} не відповідає"))),
    }
}

// ---------------------------------------------------------------- закріплений сервер

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Featured {
    pub id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub mc_version: String,
    pub loader: String,
    /// Модрінт-слаги модів, що ставляться в збірку сервера.
    #[serde(default)]
    pub mods: Vec<String>,
    /// Модрінт-слаги модів, які треба прибрати зі збірки (наприклад, що валять гру).
    #[serde(default)]
    pub remove_mods: Vec<String>,
    /// Моди за прямим посиланням з shotam.today, поки їх немає на Modrinth.
    /// Файл, якого вже немає в списку (нова версія, переїзд на Modrinth), лаунчер прибирає.
    #[serde(default)]
    pub direct_mods: Vec<DirectMod>,
    /// Список прийшов з launcher.json. Вбудований (сайт недоступний чи файл зіпсований)
    /// не знає модів за посиланням, тож за ним нічого не прибираємо.
    #[serde(skip)]
    pub remote: bool,
    #[serde(default)]
    pub website: Option<String>,
    #[serde(default)]
    pub description_uk: String,
    #[serde(default)]
    pub description_en: String,
}

/// Мітка `projectId` у content.json для модів, поставлених за прямим посиланням.
pub const DIRECT: &str = "direct";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DirectMod {
    /// Ім'я файлу в теці mods.
    pub file: String,
    pub url: String,
    pub sha1: String,
}

/// Вбудовані налаштування. Сервер може перевизначити їх файлом https://shotam.today/launcher.json
/// (той самий формат) — тоді нова версія гри не вимагає оновлення лаунчера.
pub fn builtin() -> Featured {
    Featured {
        id: "shotam".into(),
        name: "Shotam".into(),
        address: "shotam.today".into(),
        port: 25565,
        mc_version: "1.21.11".into(),
        loader: "fabric".into(),
        mods: ["simple-voice-chat", "fastpackload", "instantreload", "packforge", "patpat"].map(String::from).to_vec(),
        // ZenyFast валить гру на файлі з пробілом у будь-якому ресурспаку гравця.
        // ResourcePackCached 1.3.0 знімає всі паки сервера, яких не було в останньому надсиланні:
        // додатковий пак (/платівки) викидав пак ItemsAdder.
        remove_mods: vec!["zenyfast".into(), "resourcepackcached".into()],
        direct_mods: vec![],
        remote: false,
        website: Some("https://shotam.today".into()),
        description_uk: "Український сервер виживання з власними плагінами, косметикою й голосовим чатом.".into(),
        description_en: "Ukrainian survival server with custom plugins, cosmetics and voice chat.".into(),
    }
}

fn valid(f: &Featured) -> bool {
    let host_ok = !f.address.is_empty() && f.address.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    let mods_ok = f.mods.iter().chain(&f.remove_mods).all(|m| !m.is_empty() && m.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    // Лише з нашого сайту, лише .jar з простим ім'ям і перевіркою SHA-1.
    let direct_ok = f.direct_mods.iter().all(|d| {
        d.url.starts_with("https://shotam.today/")
            && d.file.ends_with(".jar")
            && !d.file.starts_with('.')
            && d.file.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
            && d.sha1.len() == 40
            && d.sha1.chars().all(|c| c.is_ascii_hexdigit())
    }) && f.direct_mods.iter().enumerate().all(|(i, d)| f.direct_mods[..i].iter().all(|p| p.file != d.file));
    // Назва стає назвою збірки: з недопустимою кнопка «Грати» не створила б її.
    let name_ok = crate::instances::validate_name(&f.name).is_ok();
    host_ok && mods_ok && direct_ok && name_ok && crate::mojang::install::check_id(&f.mc_version).is_ok() && LOADERS.contains(&f.loader.as_str()) && f.id == "shotam"
}

/// launcher.json приймаємо лише з підписом `launcher.json.sig` ключем оновлень ЛІЯ (той самий
/// pubkey, що в tauri.conf.json; приватний ключ лише на ПК автора): злам сайту не підмінить
/// гравцям моди чи адресу сервера, лаунчер тоді візьме вбудований список.
fn signed(json: &[u8], sig_b64: &str) -> bool {
    use base64::Engine;
    use minisign_verify::{PublicKey, Signature};
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.decode(s.trim()).ok().and_then(|b| String::from_utf8(b).ok());
    let Ok(conf) = serde_json::from_str::<serde_json::Value>(include_str!("../tauri.conf.json")) else { return false };
    let Some(key) = conf["plugins"]["updater"]["pubkey"].as_str().and_then(b64).and_then(|k| PublicKey::decode(&k).ok()) else { return false };
    let Some(sig) = b64(sig_b64).and_then(|s| Signature::decode(&s).ok()) else { return false };
    key.verify(json, &sig, false).is_ok()
}

pub async fn featured(ctx: &Ctx) -> Featured {
    let get = |url: &'static str| async move {
        let resp = ctx.http.get(url).timeout(Duration::from_secs(4)).send().await.ok()?.error_for_status().ok()?;
        resp.bytes().await.ok()
    };
    let remote = async {
        let (json, sig) = tokio::join!(get("https://shotam.today/launcher.json"), get("https://shotam.today/launcher.json.sig"));
        let (json, sig) = (json?, sig?);
        if !signed(&json, std::str::from_utf8(&sig).ok()?) {
            return None;
        }
        serde_json::from_slice::<Featured>(&json).ok().filter(valid).map(|f| Featured { remote: true, ..f })
    };
    remote.await.unwrap_or_else(builtin)
}

// ---------------------------------------------------------------- servers.dat

fn nbt_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// Запис сервера в списку: тіло TAG_Compound без байта типу. Ресурспак сервера дозволено.
fn server_entry(name: &str, ip: &str) -> Vec<u8> {
    let mut b = Vec::new();
    for (k, v) in [("name", name), ("ip", ip)] {
        b.push(8);
        nbt_str(&mut b, k);
        nbt_str(&mut b, v);
    }
    accept_tag(&mut b);
    b.push(0);
    b
}

fn accept_tag(b: &mut Vec<u8>) {
    b.push(1);
    nbt_str(b, "acceptTextures");
    b.push(1);
}

fn be(b: &[u8], i: usize, w: usize) -> Option<usize> {
    let s = b.get(i..i + w)?;
    Some(if w == 2 { u16::from_be_bytes([s[0], s[1]]) as usize } else { i32::from_be_bytes([s[0], s[1], s[2], s[3]]).max(0) as usize })
}

/// Довжина значення тегу типу `t` на початку `b`. None — обрізаний чи незнайомий формат.
fn nbt_len(t: u8, b: &[u8]) -> Option<usize> {
    nbt_len_at(t, b, 0)
}

/// `depth` обмежує вкладеність: servers.dat з модпака не має переповнити стек.
fn nbt_len_at(t: u8, b: &[u8], depth: u32) -> Option<usize> {
    if depth > 64 {
        return None;
    }
    let len = match t {
        1 => 1,
        2 => 2,
        3 | 5 => 4,
        4 | 6 => 8,
        7 => 4 + be(b, 0, 4)?,
        8 => 2 + be(b, 0, 2)?,
        11 => 4 + 4 * be(b, 0, 4)?,
        12 => 4 + 8 * be(b, 0, 4)?,
        9 => {
            let (et, mut i) = (*b.first()?, 5);
            for _ in 0..be(b, 1, 4)? {
                i += nbt_len_at(et, b.get(i..)?, depth + 1)?;
            }
            i
        }
        10 => {
            let mut i = 0;
            loop {
                let tt = *b.get(i)?;
                i += 1;
                if tt == 0 {
                    break i;
                }
                i += 2 + be(b, i, 2)?;
                i += nbt_len_at(tt, b.get(i..)?, depth + 1)?;
            }
        }
        _ => return None,
    };
    (len <= b.len()).then_some(len)
}

/// Поля запису сервера: (тип, назва, значення).
fn fields(c: &[u8]) -> Option<Vec<(u8, &[u8], &[u8])>> {
    let (mut v, mut i) = (vec![], 0);
    loop {
        let t = *c.get(i)?;
        if t == 0 {
            return Some(v);
        }
        let n = be(c, i + 1, 2)?;
        let name = c.get(i + 3..i + 3 + n)?;
        i += 3 + n;
        let len = nbt_len(t, c.get(i..)?)?;
        v.push((t, name, &c[i..i + len]));
        i += len;
    }
}

/// Шукає сервер з адресою рівно `ip` і дозволяє йому ресурспак, якщо гравець ще не обирав
/// (свою відмову він зберігає). Повертає (чи знайдено, новий вміст). None — незнайомий формат.
fn accept_textures(dat: &[u8], ip: &str) -> Option<(bool, Vec<u8>)> {
    if dat.len() < 19 || dat[..6] != [10, 0, 0, 9, 0, 7] || &dat[6..13] != b"servers" {
        return None;
    }
    let count = be(dat, 14, 4)?;
    if dat[13] != 10 {
        return (count == 0).then(|| (false, dat.to_vec()));
    }
    let (mut out, mut i, mut found) = (dat[..18].to_vec(), 18, false);
    for _ in 0..count {
        let len = nbt_len(10, &dat[i..])?;
        let entry = &dat[i..i + len];
        let f = fields(entry)?;
        let mine = f.iter().any(|(t, n, v)| *t == 8 && *n == b"ip" && v.get(2..) == Some(ip.as_bytes()));
        out.extend_from_slice(&entry[..len - 1]);
        if mine && !f.iter().any(|(_, n, _)| *n == b"acceptTextures") {
            accept_tag(&mut out);
        }
        out.push(0);
        found |= mine;
        i += len;
    }
    out.extend_from_slice(&dat[i..]);
    Some((found, out))
}

/// Список серверів гри (нестиснений NBT) з одним сервером.
pub fn servers_dat(name: &str, ip: &str) -> Vec<u8> {
    let mut b = vec![10u8];
    nbt_str(&mut b, "");
    b.push(9);
    nbt_str(&mut b, "servers");
    b.push(10);
    b.extend_from_slice(&1i32.to_be_bytes());
    b.extend(server_entry(name, ip));
    b.push(0); // кінець кореня
    b
}

/// Додає сервер на початок наявного списку. Гра пише корінь з єдиним тегом «servers» першим,
/// тож розбирати решту записів не треба. Незнайомий формат — None (файл не чіпаємо).
fn prepend_server(dat: &[u8], name: &str, ip: &str) -> Option<Vec<u8>> {
    if dat.len() < 19 || dat[..6] != [10, 0, 0, 9, 0, 7] || &dat[6..13] != b"servers" {
        return None;
    }
    let count = i32::from_be_bytes(dat[14..18].try_into().ok()?);
    // Порожній список гра пише з типом TAG_End.
    if !(dat[13] == 10 || (dat[13] == 0 && count == 0)) {
        return None;
    }
    let mut out = dat[..13].to_vec();
    out.push(10);
    out.extend_from_slice(&(count + 1).to_be_bytes());
    out.extend(server_entry(name, ip));
    out.extend_from_slice(&dat[18..]);
    Some(out)
}

/// Закріплений сервер у списку «Мультиплеєр» збірки: створює список або дописує сервер, якщо його там немає.
/// Адреса та сама, що в швидкому вході (launch.rs), інакше гра візьме інший запис, без дозволу на ресурспак.
pub fn seed_servers(game_dir: &std::path::Path, f: &Featured) {
    if !f.name.is_ascii() {
        return;
    }
    let path = game_dir.join("servers.dat");
    let ip = if f.port == 25565 { f.address.clone() } else { format!("{}:{}", f.address, f.port) };
    let data = match std::fs::read(&path) {
        Ok(dat) => match accept_textures(&dat, &ip) {
            Some((true, out)) if out != dat => out,
            Some((false, _)) => match prepend_server(&dat, &f.name, &ip) {
                Some(d) => d,
                None => return,
            },
            _ => return,
        },
        Err(_) => servers_dat(&f.name, &ip),
    };
    let _ = std::fs::create_dir_all(game_dir);
    let _ = crate::util::write_atomic(&path, &data);
}

#[cfg(test)]
mod tests {
    #[test]
    fn servers_nbt() {
        let b = super::servers_dat("Shotam", "shotam.today");
        // TAG_Compound "" → TAG_List "servers" of 1 TAG_Compound
        assert_eq!(&b[..3], &[10, 0, 0]);
        assert_eq!(&b[3..13], &[9, 0, 7, b's', b'e', b'r', b'v', b'e', b'r', b's']);
        assert_eq!(&b[13..18], &[10, 0, 0, 0, 1]);
        assert!(b.windows(12).any(|w| w == b"shotam.today"));
        assert_eq!(&b[b.len() - 2..], &[0, 0]);

        // Дописування на початок: лічильник +1, старий запис і хвіст кореня на місці.
        let two = super::prepend_server(&super::servers_dat("Old", "old.net"), "Shotam", "shotam.today").unwrap();
        assert_eq!(&two[13..18], &[10, 0, 0, 0, 2]);
        let shotam = two.windows(12).position(|w| w == b"shotam.today").unwrap();
        let old = two.windows(7).position(|w| w == b"old.net").unwrap();
        assert!(shotam < old);
        assert_eq!(&two[two.len() - 2..], &[0, 0]);
        // Порожній список (тип TAG_End) стає списком записів.
        let empty = [10, 0, 0, 9, 0, 7, b's', b'e', b'r', b'v', b'e', b'r', b's', 0, 0, 0, 0, 0, 0];
        assert_eq!(&super::prepend_server(&empty, "S", "s.net").unwrap()[13..18], &[10, 0, 0, 0, 1]);
        assert!(super::prepend_server(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "S", "s").is_none());
    }

    /// Запис, як його пише гра: зі значком і без acceptTextures, поки гравець не обрав.
    fn game_entry(ip: &str, accept: Option<u8>) -> Vec<u8> {
        let mut b = vec![1];
        super::nbt_str(&mut b, "hidden");
        b.push(0);
        for (k, v) in [("ip", ip), ("name", "Minecraft Server"), ("icon", "iVBORw0KGgo")] {
            b.push(8);
            super::nbt_str(&mut b, k);
            super::nbt_str(&mut b, v);
        }
        if let Some(a) = accept {
            b.push(1);
            super::nbt_str(&mut b, "acceptTextures");
            b.push(a);
        }
        b.push(0);
        b
    }

    fn list(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![10, 0, 0, 9, 0, 7, b's', b'e', b'r', b'v', b'e', b'r', b's', 10];
        b.extend_from_slice(&(entries.len() as i32).to_be_bytes());
        entries.iter().for_each(|e| b.extend(e));
        b.push(0);
        b
    }

    fn accepts(dat: &[u8], ip: &str) -> Option<u8> {
        let mut i = 18;
        loop {
            let len = super::nbt_len(10, &dat[i..]).unwrap();
            let f = super::fields(&dat[i..i + len]).unwrap();
            if f.iter().any(|(_, n, v)| *n == b"ip" && v.get(2..) == Some(ip.as_bytes())) {
                return f.iter().find(|(_, n, _)| *n == b"acceptTextures").map(|(_, _, v)| v[0]);
            }
            i += len;
        }
    }

    #[test]
    fn server_pack_allowed() {
        // Свій запис гри «shotam.today:25565» не плутаємо з «shotam.today».
        let dat = list(&[game_entry("other.net", None), game_entry("shotam.today:25565", None), game_entry("shotam.today", None)]);
        let (found, out) = super::accept_textures(&dat, "shotam.today").unwrap();
        assert!(found);
        assert_eq!(accepts(&out, "shotam.today"), Some(1));
        assert_eq!(accepts(&out, "shotam.today:25565"), None);
        assert_eq!(accepts(&out, "other.net"), None);
        assert_eq!(&out[out.len() - 1..], &[0]);
        // Повторно нічого не змінюється, а відмову гравця не чіпаємо.
        assert_eq!(super::accept_textures(&out, "shotam.today").unwrap().1, out);
        let declined = list(&[game_entry("shotam.today", Some(0))]);
        assert_eq!(super::accept_textures(&declined, "shotam.today").unwrap().1, declined);
        // Немає запису: дописуємо свій, уже з дозволом.
        let (found, _) = super::accept_textures(&list(&[game_entry("shotam.today:25565", None)]), "shotam.today").unwrap();
        assert!(!found);
        assert_eq!(accepts(&super::servers_dat("Shotam", "shotam.today"), "shotam.today"), Some(1));
    }

    #[test]
    fn varints() {
        let mut v = Vec::new();
        super::varint(300, &mut v);
        assert_eq!(v, vec![0xac, 0x02]);
        v.clear();
        super::varint(-1, &mut v);
        assert_eq!(v, vec![0xff, 0xff, 0xff, 0xff, 0x0f]);
        assert!(super::valid(&super::builtin()));
        let long = super::Featured { name: "S".repeat(49), ..super::builtin() };
        assert!(!super::valid(&long));
    }

    #[test]
    fn direct_mods() {
        // Як у shotam.today/launcher.json: невалідний файл відкинув би весь список сервера.
        let json = r#"{"id":"shotam","name":"Shotam","address":"shotam.today","port":25565,"mcVersion":"1.21.11","loader":"fabric",
            "mods":["simple-voice-chat"],"removeMods":["zenyfast"],
            "directMods":[{"file":"shotam-1.1.1.jar","url":"https://shotam.today/mod/shotam-1.1.1.jar","sha1":"672793dfa5537429488ca32f47c7406fbec67470"}]}"#;
        let f: super::Featured = serde_json::from_str(json).unwrap();
        assert!(super::valid(&f));
        let with = |file: &str, url: &str, sha1: &str| super::Featured { direct_mods: vec![super::DirectMod { file: file.into(), url: url.into(), sha1: sha1.into() }], ..f.clone() };
        let sha = "672793dfa5537429488ca32f47c7406fbec67470";
        assert!(!super::valid(&with("shotam.jar", "https://evil.example/shotam.jar", sha)));
        assert!(!super::valid(&with("../shotam.jar", "https://shotam.today/mod/shotam.jar", sha)));
        assert!(!super::valid(&with("shotam.zip", "https://shotam.today/mod/shotam.zip", sha)));
        assert!(!super::valid(&with("shotam.jar", "https://shotam.today/mod/shotam.jar", "xyz")));
    }

    #[test]
    fn launcher_json_signature() {
        // Зразок підписано ключем оновлень (npx tauri signer sign), як і справжній launcher.json.
        let json = include_bytes!("testdata/launcher.json");
        let sig = include_str!("testdata/launcher.json.sig");
        assert!(super::signed(json, sig));
        let mut tampered = json.to_vec();
        tampered.push(b' ');
        assert!(!super::signed(&tampered, sig));
        assert!(!super::signed(json, ""));
        assert!(!super::signed(json, "bm90IGEgc2lnbmF0dXJl"));
    }
}
