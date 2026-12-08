//! Finestre: sfondo del desktop (una per monitor), impostazioni, schermo intero.
use crate::desktop::{self, Monitor};
use crate::state::{cfg_bool, cfg_str, log, url, S};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tauri::utils::config::BackgroundThrottlingPolicy;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::HWND;

fn hwnd_of(w: &WebviewWindow) -> Option<HWND> {
    w.hwnd().ok().map(|h| HWND(h.0 as *mut core::ffi::c_void))
}

fn ext(u: String) -> WebviewUrl {
    WebviewUrl::External(u.parse().expect("url"))
}

fn targets() -> Vec<Monitor> {
    let mons = desktop::monitors();
    let sel = cfg_str("monitor");
    if sel == "all" {
        return mons;
    }
    let i: usize = sel.parse().unwrap_or(0);
    let i = if i < mons.len() { i } else { 0 };
    mons.get(i).cloned().into_iter().collect()
}

struct Wall {
    parent: HWND,
    mon: Monitor,
}

fn create_wall(app: &AppHandle, m: &Monitor) -> Result<WebviewWindow, String> {
    let w = WebviewWindowBuilder::new(app, format!("wall-{}", m.i), ext(format!("{}?wall&mon={}", url(), m.i)))
        .title(format!("SpotifyOrbitWallpaper[{}]", m.i))
        .decorations(false)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .shadow(false)
        .background_throttling(BackgroundThrottlingPolicy::Disabled)
        .build()
        .map_err(|e| e.to_string())?;
    let _ = w.set_position(PhysicalPosition::new(m.x, m.y));
    let _ = w.set_size(PhysicalSize::new(m.w as u32, m.h as u32));
    Ok(w)
}

pub fn stop_walls(app: &AppHandle) {
    for (label, w) in app.webview_windows() {
        if label.starts_with("wall-") {
            let _ = w.destroy();
        }
    }
}

/// Accende o spegne il disegno di WebView2. Spenta, la pagina non disegna nulla e la GPU resta libera;
/// serve quando lo sfondo è coperto dalle finestre (WebView2, a differenza di Edge, non se ne accorge da solo).
/// Da spenta chiede anche a WebView2 di tenere la memoria al minimo (libera immagini e superfici in GPU).
fn set_rendering(w: &WebviewWindow, on: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;
    let _ = w.with_webview(move |pw| unsafe {
        let ctl = pw.controller();
        let _ = ctl.SetIsVisible(on);
        if let Ok(wv) = ctl.CoreWebView2() {
            if let Ok(wv19) = wv.cast::<ICoreWebView2_19>() {
                let lvl = if on { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW };
                let _ = wv19.SetMemoryUsageTargetLevel(lvl);
            }
        }
    });
}

/// Priorità del processo: «sotto la norma» nelle modalità Bilanciata e Risparmio, così giochi e altre app
/// pesanti hanno la precedenza sul processore. I processi di WebView2 avviati dopo la ereditano.
fn set_priority(low: bool) {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS};
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), if low { BELOW_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
    }
}

pub fn thread(app: AppHandle) {
    let mut walls: HashMap<i32, Wall> = HashMap::new();
    let mut drawing: HashMap<i32, bool> = HashMap::new(); // stato del disegno per ogni monitor
    let mut last_fs: Option<std::time::Instant> = None; // ultimo momento con un gioco o un film a schermo intero
    let mut last_low: Option<bool> = None; // priorità impostata
    let mut last_raise_log: HashMap<i32, Instant> = HashMap::new(); // registro al massimo una volta al minuto
    loop {
        // prima di creare le finestre: così anche i processi di WebView2 nascono con la priorità giusta
        let low = cfg_str("perfMode") != "quality";
        if last_low != Some(low) {
            set_priority(low);
            last_low = Some(low);
        }
        let t = targets();
        let want: Vec<i32> = t.iter().map(|m| m.i).collect();
        // monitor non più richiesti
        for (label, w) in app.webview_windows() {
            if let Some(i) = label.strip_prefix("wall-").and_then(|s| s.parse::<i32>().ok()) {
                if !want.contains(&i) || !S.wall_enabled.load(Ordering::SeqCst) {
                    let _ = w.destroy();
                    walls.remove(&i);
                    drawing.remove(&i);
                }
            }
        }
        let pc = cfg_bool("pauseCovered", true);
        // modalità: con un gioco o un film a schermo intero (Bilanciata e Risparmio) Orbit si ferma su tutti gli schermi.
        // Entra subito, esce 1,5 s dopo: un Alt+Tab veloce non fa ripartire e rifermare tutto.
        let fs = cfg_str("perfMode") != "quality" && cfg_bool("yieldFullscreen", true) && desktop::fullscreen_app();
        if fs {
            last_fs = Some(Instant::now());
        }
        let yielding = fs || last_fs.is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        if yielding != S.yielding.swap(yielding, Ordering::SeqCst) {
            log(if yielding { "gioco o film a schermo intero: Orbit in pausa" } else { "schermo intero finito: Orbit riparte" });
        }
        // copertura grezza, senza «pauseCovered»: una sola chiamata per monitor a ogni giro
        let raw: HashMap<i32, bool> = t.iter().map(|m| (m.i, desktop::covered(m))).collect();
        let cm: HashMap<i32, bool> = raw.iter().map(|(i, c)| (*i, yielding || (pc && *c))).collect();
        // il principale coperto, anche se «pauseCovered» è spento (per gli schermi secondari); mai durante la pausa per i giochi
        let primary_cov = if !yielding && S.wall_enabled.load(Ordering::SeqCst) && cfg_str("monitor") == "all" {
            desktop::monitors()
                .iter()
                .find(|m| m.primary)
                .map(|p| raw.get(&p.i).copied().unwrap_or_else(|| desktop::covered(p)))
                .unwrap_or(false)
        } else {
            false
        };
        S.primary_covered.store(primary_cov, Ordering::SeqCst);
        S.covered.store(cm.values().any(|v| *v), Ordering::SeqCst);
        *S.covered_map.lock().unwrap() = cm.clone();
        for (i, cov) in &cm {
            let on = !cov;
            if drawing.get(i) != Some(&on) {
                if let Some(w) = app.get_webview_window(&format!("wall-{i}")) {
                    set_rendering(&w, on);
                    drawing.insert(*i, on);
                }
            }
        }
        if !S.wall_enabled.load(Ordering::SeqCst) {
            *S.wall_state.lock().unwrap() = "spento".into();
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let mut ok = true;
        for m in &t {
            let label = format!("wall-{}", m.i);
            match app.get_webview_window(&label) {
                None => match create_wall(&app, m) {
                    Ok(w) => match hwnd_of(&w).ok_or_else(|| "hwnd".to_string()).and_then(|h| desktop::embed(h, m)) {
                        Ok(parent) => {
                            log(format!("sfondo agganciato {} {}x{}", m.i, m.w, m.h));
                            walls.insert(m.i, Wall { parent, mon: m.clone() });
                            drawing.remove(&m.i); // al prossimo giro si allinea con lo stato coperto/scoperto
                        }
                        Err(e) => {
                            log(format!("aggancio sfondo {}: {e}", m.i));
                            let _ = w.destroy();
                            ok = false;
                        }
                    },
                    Err(e) => {
                        log(format!("finestra sfondo {}: {e}", m.i));
                        ok = false;
                    }
                },
                Some(w) => {
                    let Some(h) = hwnd_of(&w) else { continue };
                    let (l, tp, r, b) = desktop::rect(h);
                    let wall = walls.get(&m.i);
                    let moved = wall.map(|x| desktop::parent_of(h) != Some(x.parent) || x.mon != *m).unwrap_or(true)
                        || (l - m.x).abs() > 2
                        || (tp - m.y).abs() > 2
                        || ((r - l) - m.w).abs() > 2
                        || ((b - tp) - m.h).abs() > 2
                        || !desktop::looks_embedded(h);
                    if moved {
                        match desktop::embed(h, m) {
                            Ok(parent) => {
                                walls.insert(m.i, Wall { parent, mon: m.clone() });
                                log(format!("sfondo riposizionato {}", m.i));
                            }
                            Err(e) => {
                                log(format!("riaggancio {}: {e}", m.i));
                                ok = false;
                            }
                        }
                    } else if desktop::buried(h) {
                        // Explorer ha rimesso il suo sfondo sopra Orbit: si torna sopra senza riagganciare
                        let raised = walls.get(&m.i).is_some_and(|x| desktop::raise(h, x.parent));
                        if last_raise_log.get(&m.i).is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                            log(format!("sfondo di Windows sopra Orbit {}: {}", m.i, if raised { "rimesso sopra" } else { "non riuscito" }));
                            last_raise_log.insert(m.i, Instant::now());
                        }
                    }
                }
            }
        }
        *S.wall_state.lock().unwrap() = if ok { "agganciato".into() } else { "avvio della finestra".into() };
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn open_settings(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let app2 = app.clone();
    // le finestre si creano fuori dal thread degli eventi (su Windows crearle lì può bloccare)
    std::thread::spawn(move || {
        if let Err(e) = WebviewWindowBuilder::new(&app2, "settings", ext(format!("{}?settings", url())))
            .title("Spotify Orbit — Impostazioni")
            .inner_size(1180.0, 780.0)
            .min_inner_size(720.0, 480.0)
            .center()
            .build()
        {
            log(format!("finestra impostazioni: {e}"));
        }
    });
}

pub fn open_full(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("full") {
        let _ = w.set_focus();
        return;
    }
    let app2 = app.clone();
    std::thread::spawn(move || {
        if let Err(e) = WebviewWindowBuilder::new(&app2, "full", ext(url())).title("Spotify Orbit").fullscreen(true).build() {
            log(format!("finestra a schermo intero: {e}"));
        }
    });
}
