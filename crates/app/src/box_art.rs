//! Game box art for the category picker. Each picture is fetched once in the background, from
//! the same picture servers chat avatars may come from, and kept while Rosorah runs.
use eframe::egui;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, mpsc},
    time::Duration,
};

/// Box art is kept at the size Twitch's search address asks for: 104×144.
const WIDTH: u32 = 104;
const HEIGHT: u32 = 144;
/// Plenty for a few searches' worth of games.
const KEEP: usize = 300;

enum Art {
    Loading,
    Loaded(egui::ColorImage),
    Ready(egui::TextureHandle),
    Missing,
}
#[derive(Default)]
struct Store {
    art: HashMap<String, Art>,
    jobs: Option<mpsc::Sender<String>>,
    ctx: Option<egui::Context>,
}
fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(Default::default)
}

/// The picture at `url`, once loaded; asking starts loading it.
pub fn get(ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
    if url.is_empty() {
        return None;
    }
    let mut s = store().lock().unwrap();
    s.ctx.get_or_insert_with(|| ctx.clone());
    match s.art.get(url) {
        Some(Art::Ready(texture)) => return Some(texture.clone()),
        Some(Art::Loading | Art::Missing) => return None,
        Some(Art::Loaded(_)) => {
            let Some(Art::Loaded(image)) = s.art.remove(url) else { unreachable!() };
            let texture = ctx.load_texture(format!("box-art-{url}"), image, egui::TextureOptions::LINEAR);
            s.art.insert(url.into(), Art::Ready(texture.clone()));
            return Some(texture);
        }
        None => (),
    }
    if s.art.len() >= KEEP {
        s.art.retain(|_, a| matches!(a, Art::Loading));
    }
    s.art.insert(url.into(), Art::Loading);
    let jobs = s.jobs.get_or_insert_with(|| {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("box-art".into()).spawn(move || work(rx));
        tx
    });
    let _ = jobs.send(url.into());
    None
}

fn work(rx: mpsc::Receiver<String>) {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(3))
        .user_agent("Mozilla/5.0 Rosorah Studio")
        .build()
    else {
        return;
    };
    for url in rx {
        let art = download(&client, &url).map_or(Art::Missing, Art::Loaded);
        let mut s = store().lock().unwrap();
        s.art.insert(url, art);
        if let Some(ctx) = &s.ctx {
            ctx.request_repaint();
        }
    }
}

fn download(client: &reqwest::blocking::Client, url: &str) -> Option<egui::ColorImage> {
    if !crate::avatars::safe(url) {
        return None;
    }
    let reply = client.get(url).send().ok()?.error_for_status().ok()?;
    if reply.content_length().is_some_and(|n| n > 4 << 20) {
        return None;
    }
    let bytes = reply.bytes().ok()?;
    if bytes.len() > 4 << 20 {
        return None;
    }
    let image = image::load_from_memory(&bytes).ok()?;
    if image.width() == 0 || image.height() == 0 || image.width() > 4096 || image.height() > 4096 {
        return None;
    }
    let image = image.resize_to_fill(WIDTH, HEIGHT, image::imageops::FilterType::Triangle).to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([WIDTH as usize, HEIGHT as usize], image.as_raw()))
}
