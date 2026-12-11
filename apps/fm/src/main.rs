//! Cheip FM: the FM radio of the Galaxy Tab A (SC2331) as a Cheip app that
//! runs as its own program. A Rust port of the Nura app (gtexslte-fm-ui,
//! Python GTK3 + GLES): visualizer, RDS, DSP and 6-band EQ, RF and silicon
//! telemetry, outputs, recording. It talks to gtexslte-fmd over
//! /run/gtexslte-fm.sock (one JSON object per line, a status snapshot back)
//! and follows the shell's theme through $XDG_RUNTIME_DIR/cheip-theme.txt.
//! Favourites and settings are the same files as the Nura app
//! (~/.config/gtexslte-fm/presets.json and ui.json).

slint::include_modules!();

#[macro_use]
#[path = "../../../shell/src/theme_file.rs"]
mod theme_file;

mod theme {
    use crate::Theme;
    crate::theme_io!(Theme);
}

use serde_json::{json, Value};
use slint::{ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SOCK: &str = "/run/gtexslte-fm.sock";
const PANEL: &str = "/sys/devices/platform/20800000.display/hw_status";
const PROFILES: [&str; 5] = ["urban", "balanced", "dx", "narrow", "ultranarrow"];
const EQ_PRESETS: [&str; 6] = ["flat", "voice", "bass", "music", "dx_dehiss", "off"];
const DSP: [(&str, &str); 9] = [
    ("multipath", "Anti-multipercurso"),
    ("stereo_blend", "Blend estéreo automático"),
    ("highcut_auto", "Corte de agudos automático"),
    ("nr", "Redução de ruído"),
    ("agc", "AGC inteligente"),
    ("stereo_widen", "Estéreo ampliado (1,15×)"),
    ("loudness", "Loudness"),
    ("dyn_eq", "EQ dinâmico"),
    ("voice_enhance", "Realce de voz"),
];
/// region index on screen -> (region, de-emphasis µs) for set_region, as the Nura app
const REGIONS: [(i32, i32); 4] = [(1, 75), (1, 50), (0, 75), (2, 50)];

/// radio on: status ~7 times a second (visualizer, RDS); off: once a second
static FAST: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct St {
    presets: Vec<(i32, String)>,
    stations: Vec<Station>,
    /// outputs from list_outputs: speaker, headphones, bt:<addr>
    outputs: Vec<String>,
    /// the output picked (ui.json), and the one the lease asks for now
    want_output: String,
    cur_output: String,
    lease: Option<mpsc::Sender<String>>,
    last_err: String,
    peaks: [f32; 16],
    eq: Vec<f32>,
    dsp: Vec<Toggle>,
    tuning_to: Option<(i32, Instant)>,
    cfg: Value,
    toast: Option<slint::Timer>,
}

thread_local! {
    static ST: RefCell<St> = RefCell::new(St::default());
}

fn rpc(req: &Value, timeout: Duration) -> std::io::Result<Value> {
    let mut s = UnixStream::connect(SOCK)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(format!("{req}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Slider moves pile up while a command is on its way: only the newest of
/// each kind is sent, the rest keep their order
fn collapse(q: Vec<Value>) -> Vec<Value> {
    const LAST_ONLY: [&str; 6] = ["tune", "set_volume", "set_balance", "set_if_shift", "set_rf_atten", "set_seek"];
    let mut out = Vec::new();
    for (i, c) in q.iter().enumerate() {
        let k = c["cmd"].as_str().unwrap_or("");
        if LAST_ONLY.contains(&k) && q[i + 1..].iter().any(|o| o["cmd"] == k) {
            continue;
        }
        out.push(c.clone());
    }
    out
}

fn post(ui: &slint::Weak<FmWindow>, r: std::io::Result<Value>) {
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            apply(&ui, r);
        }
    });
}

fn panel_off() -> bool {
    std::fs::read_to_string(PANEL).map(|t| t.contains("soft_off=1")).unwrap_or(false)
}

fn mhz(f10: i32) -> String {
    format!("{:.1}", f10 as f32 / 100.0)
}

fn toast(ui: &FmWindow, text: &str) {
    ui.global::<Fm>().set_toast(text.into());
    let w = ui.as_weak();
    let t = slint::Timer::default();
    t.start(slint::TimerMode::SingleShot, Duration::from_millis(2600), move || {
        if let Some(ui) = w.upgrade() {
            ui.global::<Fm>().set_toast("".into());
        }
    });
    ST.with(|s| s.borrow_mut().toast = Some(t));
}

fn num(v: &Value, d: i64) -> i32 {
    v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)).unwrap_or(d) as i32
}
fn real(v: &Value, d: f64) -> f64 {
    v.as_f64().unwrap_or(d)
}
fn flag(v: &Value) -> bool {
    v.as_bool().unwrap_or_else(|| v.as_i64().unwrap_or(0) != 0)
}
fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_string()
}
fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}
fn pair(k: &str, v: String) -> Pair {
    Pair { k: k.into(), v: v.into() }
}
/// dB (about -60..0) -> 0..1 for the meters
fn db01(db: f64) -> f32 {
    ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32
}

/// The EQ curve through the 6 bands (dB), in a 600 x 100 box: 0 dB in the
/// middle, ±12 dB at the edges, flat to both sides
fn eq_path(db: &[f32]) -> String {
    let y = |d: f32| 50.0 - d.clamp(-12.0, 12.0) / 12.0 * 45.0;
    let mut s = format!("M 0 {:.1}", y(db.first().copied().unwrap_or(0.0)));
    for (i, d) in db.iter().enumerate() {
        s.push_str(&format!(" L {} {:.1}", 50 + i * 100, y(*d)));
    }
    s.push_str(&format!(" L 600 {:.1}", y(db.last().copied().unwrap_or(0.0))));
    s
}

fn region_index(region: i32, deemph: i32) -> i32 {
    match (region, deemph) {
        (0, _) => 2,
        (2, _) => 3,
        (_, 50) => 1,
        _ => 0,
    }
}

/// Holds the daemon's exclusive output lease: FM straight to the codec with
/// aplay (or to a Bluetooth device). Cheip has no PipeWire, and without the
/// lease the daemon plays through pw-cat, which is not there: silence. The
/// daemon gives the audio back, and turns the radio off, when this
/// connection closes (the app went away)
fn lease(rx: mpsc::Receiver<String>) {
    let line = |o: &str| format!("{}\n", json!({"cmd": "exclusive", "enabled": true, "output": o}));
    let Ok(mut out) = rx.recv() else { return };
    loop {
        let Ok(mut s) = UnixStream::connect(SOCK) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        let mut alive = s.write_all(line(&out).as_bytes()).is_ok();
        let mut buf = [0u8; 16384];
        while alive {
            // replies are status snapshots: dropped; EOF = the daemon restarted
            match std::io::Read::read(&mut s, &mut buf) {
                Ok(0) => alive = false,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => alive = false,
            }
            match rx.try_recv() {
                Ok(o) => {
                    out = o;
                    alive = alive && s.write_all(line(&out).as_bytes()).is_ok();
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The output to use: the one picked, but the speaker while no headphones
/// are in (they are the antenna too, and the stock app plays in them)
fn effective_output(want: &str, jack: bool) -> String {
    if want == "headphones" && !jack { "speaker".into() } else { want.into() }
}

fn route(jack: bool) {
    ST.with(|s| {
        let mut s = s.borrow_mut();
        let eff = effective_output(&s.want_output, jack);
        if eff != s.cur_output {
            if let Some(l) = &s.lease {
                let _ = l.send(eff.clone());
            }
            s.cur_output = eff;
        }
    });
}

/// A reply from the daemon on screen (status snapshot, output list or an error)
fn apply(ui: &FmWindow, r: std::io::Result<Value>) {
    let fm = ui.global::<Fm>();
    let v = match r {
        Ok(v) => v,
        Err(_) => {
            fm.set_online(false);
            fm.set_powered(false);
            FAST.store(false, Ordering::Relaxed);
            return;
        }
    };
    fm.set_online(true);
    if v["ok"] == false {
        let e = text(&v["error"]);
        toast(ui, if e.is_empty() { "O rádio recusou o comando" } else { &e });
    }
    if let Some(a) = v["outputs"].as_array() {
        show_outputs(ui, a);
    }
    if v.get("freq_10khz").is_none() {
        return;
    }
    let drag = fm.get_dragging();
    let powered = flag(&v["powered"]);
    FAST.store(powered, Ordering::Relaxed);
    fm.set_powered(powered);
    fm.set_seeking(flag(&v["seeking"]));
    fm.set_scanning(flag(&v["scanning"]));
    fm.set_scan_progress(num(&v["scan_progress"], 0));
    let (f, lo, hi) = (num(&v["freq_10khz"], 10430), num(&v["band_min"], 8750), num(&v["band_max"], 10800));
    // a tune in flight: keep showing the target until the chip is there
    // (the SC2331 answers a TUNE in ~0.5 s, doc 28)
    let tuning = ST.with(|s| {
        let mut s = s.borrow_mut();
        match s.tuning_to {
            Some((t, at)) if t != f && at.elapsed() < Duration::from_secs(3) && powered => true,
            _ => {
                s.tuning_to = None;
                false
            }
        }
    });
    fm.set_tuning(tuning);
    if !tuning {
        fm.set_freq(f);
    }
    fm.set_band_min(lo);
    fm.set_band_max(hi);
    fm.set_step(num(&v["step_10khz"], 10).max(1));
    if !drag && !tuning && hi > lo {
        fm.set_dial(((f - lo) as f32 / (hi - lo) as f32).clamp(0.0, 1.0));
    }
    if !drag {
        fm.set_vol(num(&v["volume"], 0).clamp(0, 100) as f32 / 100.0);
    }
    fm.set_muted(flag(&v["muted"]));
    fm.set_antenna(flag(&v["antenna_jack"]));
    fm.set_signal(num(&v["signal_pct"], 0));
    // signed dBm, as the chip gives it and the stock app shows it (doc 28)
    fm.set_dbm(num(&v["rssi_dbm"], -120));
    fm.set_snr(num(&v["snr"], 0));
    let amode = num(&v["audio_mode"], 0);
    fm.set_amode(amode);
    fm.set_region(region_index(num(&v["region"], 1), num(&v["deemphasis_us"], 75)));
    fm.set_rds_on(flag(&v["rds_enabled"]));
    fm.set_af_on(flag(&v["af_enabled"]));
    fm.set_af_auto(flag(&v["af_enabled"]));
    fm.set_direct_mix(flag(&v["direct_mix"]));

    // visualizer
    let spec: Vec<f32> = v["spectrum"].as_array().map(|a| a.iter().map(|x| (real(x, 0.0) / 100.0).clamp(0.0, 1.0) as f32).collect()).unwrap_or_default();
    let spec = if powered && spec.len() == 16 { spec } else { vec![0.0; 16] };
    let peaks = ST.with(|s| {
        let mut s = s.borrow_mut();
        for (p, x) in s.peaks.iter_mut().zip(&spec) {
            *p = if *x >= *p { *x } else { (*p - 0.025).max(0.0) };
        }
        s.peaks.to_vec()
    });
    fm.set_spec(model(spec));
    fm.set_peak(model(peaks));
    let vu = &v["vu"];
    let meter = |k: &str| if powered { db01(real(&vu[k], -90.0)) } else { 0.0 };
    fm.set_vu_l(meter("left_db"));
    fm.set_vu_r(meter("right_db"));
    fm.set_pk_l(meter("left_peak_db"));
    fm.set_pk_r(meter("right_peak_db"));

    // recording
    let rec = &v["recording"];
    fm.set_rec(flag(&rec["active"]));
    let secs = real(&rec["seconds"], 0.0) as i64;
    fm.set_rec_time(format!("{}:{:02}", secs / 60, secs % 60).into());

    // RDS
    let rds = &v["rds"];
    fm.set_ps(text(&rds["ps"]).into());
    fm.set_rt(text(&rds["rt"]).into());
    let rtp = &rds["rt_plus"];
    let (artist, title) = (text(&rtp["artist"]), text(&rtp["title"]));
    fm.set_rtp(
        match (artist.is_empty(), title.is_empty()) {
            (false, false) => format!("{artist} – {title}"),
            (true, false) => title,
            (false, true) => artist,
            _ => String::new(),
        }
        .into(),
    );
    let pty = text(&rds["pty_name"]);
    let pty = if pty == "None" { String::new() } else { pty };
    fm.set_pty(pty.clone().into());
    let afs: Vec<SharedString> = rds["af"].as_array().map(|a| a.iter().map(|x| format!("{:.1}", real(x, 0.0)).into()).collect()).unwrap_or_default();
    fm.set_af(model(afs));
    fm.set_af_jumps(num(&rds["af_jumps"], 0));
    let ext = &v["ext"];
    let yn = |b: bool| if b { "sim" } else { "não" }.to_string();
    let dash = |s: String| if s.is_empty() { "—".to_string() } else { s };
    fm.set_rds_info(model(vec![
        pair("PI", if flag(&rds["has_pi"]) { text(&rds["pi"]) } else { "—".into() }),
        pair("ECC / país", format!("{} / {}", if flag(&rds["has_ecc"]) { text(&rds["ecc"]) } else { "—".into() }, dash(text(&rds["country"])))),
        pair("PTY", format!("{} ({})", dash(pty), num(&rds["pty"], 0))),
        pair("PTYN", dash(text(&rds["ptyn"]))),
        pair("TP / TA", format!("{} / {}", yn(flag(&rds["tp"])), yn(flag(&rds["ta"])))),
        pair("Música / fala", dash(text(&rds["ms"]))),
        pair("DI", dash(text(&rds["di"]))),
        pair("Indicativo (RBDS)", dash(text(&rds["callsign"]))),
        pair("EON", format!("{} redes", rds["eon"].as_array().map(|a| a.len()).unwrap_or(0))),
        pair("Hora (CT)", if flag(&ext["ct"]["valid"]) { text(&ext["ct"]["local"]) } else { "—".into() }),
        pair("Erros RDS", format!("{:.1}%", real(&rds["rds_err_pct"], 0.0))),
        pair("Grupos", format!("{} · tipos {}", num(&ext["groups"], 0), dash(text(&ext["group_types"])))),
    ]));

    // DSP and EQ
    let dsp = &v["dsp"];
    let toggles: Vec<Toggle> = DSP.iter().map(|(k, l)| Toggle { key: (*k).into(), label: (*l).into(), on: flag(&dsp[*k]) }).collect();
    let width = real(&dsp["effective_stereo_width"], 0.0);
    fm.set_stereo(powered && amode != 2 && width > 0.3);
    fm.set_dsp_live(
        format!(
            "Agora: agudos até {} Hz · estéreo {:.2} · multipercurso {} · AGC {:+.1} dB · lateral/centro {:.0} dB",
            num(&dsp["effective_highcut_hz"], 15000),
            width,
            num(&dsp["multipath_index"], 0),
            real(&dsp["agc_gain_db"], 0.0),
            real(&dsp["side_mid_db"], -60.0)
        )
        .into(),
    );
    if !drag {
        fm.set_hc(((num(&dsp["highcut_hz"], 15000) - 3000) as f32 / 12000.0).clamp(0.0, 1.0));
        fm.set_nr((num(&dsp["nr_strength"], 50) as f32 / 100.0).clamp(0.0, 1.0));
        fm.set_bal(((num(&ext["balance"], 0) + 100) as f32 / 200.0).clamp(0.0, 1.0));
        fm.set_snr_min((num(&ext["seek_min_snr"], 0) as f32 / 30.0).clamp(0.0, 1.0));
    }
    let eq = &v["eq"];
    let preset = text(&eq["preset"]);
    fm.set_eq_preset(if !flag(&eq["enabled"]) { 5 } else { EQ_PRESETS.iter().position(|p| *p == preset).map(|i| i as i32).unwrap_or(-1) });
    let bands: Vec<f32> = eq["bands_db"].as_array().map(|a| a.iter().map(|x| real(x, 0.0) as f32).collect()).unwrap_or_else(|| vec![0.0; 6]);
    let eq01: Vec<f32> = bands.iter().map(|d| ((d + 12.0) / 24.0).clamp(0.0, 1.0)).collect();
    // the same values again are not set again: the sliders would be made anew under the finger
    ST.with(|s| {
        let mut s = s.borrow_mut();
        if !drag && s.eq != eq01 {
            fm.set_eq(model(eq01.clone()));
            fm.set_eq_path(eq_path(&bands).into());
            s.eq = eq01;
        }
        if s.dsp != toggles {
            fm.set_dsp(model(toggles.clone()));
            s.dsp = toggles;
        }
    });

    // RF
    let rf = &v["rf_tuning"];
    let prof = text(&v["rf_profile"]);
    let stock = num(&rf["noise_th"], 0) == 240 && num(&rf["cfo_th"], 0) == 1500 && num(&rf["pilot_th"], 0) == 400;
    fm.set_profile(if stock { 5 } else { PROFILES.iter().position(|p| *p == prof).map(|i| i as i32).unwrap_or(-1) });
    fm.set_rf_live(
        format!(
            "Limiares: CFO {} · piloto {} · ruído {} · blend {} (histerese {}) · AGC máx {}",
            num(&rf["cfo_th"], 0),
            num(&rf["pilot_th"], 0),
            num(&rf["noise_th"], 0),
            num(&rf["blend_pthresh"], 0),
            num(&rf["blend_hyst"], 0),
            num(&rf["agc_max"], 0)
        )
        .into(),
    );
    if !drag {
        fm.set_ifs(((num(&rf["if_khz"], 128) - 80) as f32 / 80.0).clamp(0.0, 1.0));
        fm.set_att(((num(&rf["rf_atten_db"], 0) + 6) as f32 / 48.0).clamp(0.0, 1.0));
    }
    let ct = &v["center_tune"];
    fm.set_center(
        if flag(&ct["valid"]) {
            format!(
                "Centro em {:.2} MHz: −50 kHz {} dBm · 0 {} dBm · +50 kHz {} dBm → melhor {:.2} MHz",
                real(&ct["freq_mhz"], 0.0),
                num(&ct["minus50_dbm"], 0),
                num(&ct["center_dbm"], 0),
                num(&ct["plus50_dbm"], 0),
                real(&ct["best_freq_mhz"], 0.0)
            )
        } else {
            String::new()
        }
        .into(),
    );
    let hw = &v["hw_telemetry"];
    fm.set_telemetry(model(if flag(&hw["available"]) {
        vec![
            pair("Desvio (CFO)", format!("{} Hz{}", num(&hw["cfo_hz"], 0), if flag(&hw["cfo_ok"]) { "" } else { " (fora)" })),
            pair("Ruído médio / atual", format!("{} / {}", num(&hw["noise_avg"], 0), num(&hw["noise_inst"], 0))),
            pair("Piloto estéreo", num(&hw["pilot_pwr"], 0).to_string()),
            pair("Potência de entrada", num(&hw["inpwr"], 0).to_string()),
            pair("Ganho AGC", format!("{} de {}", num(&hw["agc_gain"], 0), num(&hw["agc_max"], 0))),
            pair("Multipercurso", num(&hw["mp_excursion"], 0).to_string()),
            pair("FI", format!("{} kHz", num(&hw["if_khz"], 0))),
            pair("RDS BLER", format!("{:.1}% · {} blocos bons", real(&hw["rds_bler_pct"], 0.0), num(&hw["rds_good_blocks"], 0))),
            pair("Squelch / atenuação 12 dB", format!("{} / {}", yn(flag(&hw["squelch"])), yn(flag(&hw["hw_att12db"])))),
        ]
    } else {
        vec![pair("Registradores", "ligue o rádio para ler".into())]
    }));

    // settings
    fm.set_softmute(flag(&ext["softmute"]));
    fm.set_wide(flag(&ext["wide_band"]));
    fm.set_sleep_left(num(&ext["sleep_s"], 0));
    route(flag(&v["antenna_jack"]));
    let ex = &ext["exclusive"];
    let (active, err) = (text(&ex["output"]), text(&ex["error"]));
    let new_err = ST.with(|s| {
        let mut s = s.borrow_mut();
        fm.set_sink(s.outputs.iter().position(|o| *o == active).map(|i| i as i32).unwrap_or(-1));
        (err != s.last_err).then(|| std::mem::replace(&mut s.last_err, err.clone()))
    });
    if new_err.is_some() && !err.is_empty() {
        toast(ui, &format!("Saída de áudio: {err}"));
    }
    fm.set_starred(ST.with(|s| s.borrow().presets.iter().any(|(pf, _)| *pf == f)));

    // stations found by the band scan
    let st: Vec<Station> = v["scan_stations"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    let f10 = num(&e["freq_10khz"], 0);
                    let ps = text(&e["ps"]);
                    Station {
                        f10,
                        name: (if ps.is_empty() { format!("{} MHz", mhz(f10)) } else { format!("{ps}  ·  {} MHz", mhz(f10)) }).into(),
                        detail: format!("Sinal {}%{}", num(&e["signal_pct"], 0), if flag(&e["tp"]) { " · TP" } else { "" }).into(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // the same list again is not set again: the rows would be made anew
    ST.with(|s| {
        let mut s = s.borrow_mut();
        if s.stations != st {
            fm.set_stations(model(st.clone()));
            s.stations = st;
        }
    });
}

fn show_outputs(ui: &FmWindow, a: &[Value]) {
    let ids: Vec<String> = a.iter().map(|e| text(&e["id"])).collect();
    let shown: Vec<SharedString> = a
        .iter()
        .map(|e| {
            let name = match text(&e["id"]).as_str() {
                "speaker" => "Alto-falante".to_string(),
                "headphones" => "Fone de ouvido".to_string(),
                _ => text(&e["name"]),
            };
            (if flag(&e["connected"]) { name } else { format!("{name} (desconectado)") }).into()
        })
        .collect();
    ui.global::<Fm>().set_sinks(model(shown));
    ST.with(|s| s.borrow_mut().outputs = ids);
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into())).join(".config"))
        .join("gtexslte-fm")
}

/// A temp file and a rename: a crash mid-write keeps the old file
fn save_json(name: &str, v: &Value) {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join(name);
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(v).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn load_json(name: &str) -> Value {
    std::fs::read_to_string(config_dir().join(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn presets_save() {
    let a: Vec<Value> = ST.with(|s| s.borrow().presets.iter().map(|(f, n)| json!({"freq_10khz": f, "name": n})).collect());
    save_json("presets.json", &Value::Array(a));
}

fn show_presets(ui: &FmWindow) {
    let v: Vec<Station> = ST.with(|s| {
        let mut l = s.borrow().presets.clone();
        l.sort_by_key(|(f, _)| *f);
        l.into_iter().map(|(f10, n)| Station { f10, name: n.into(), detail: "".into() }).collect()
    });
    let fm = ui.global::<Fm>();
    fm.set_presets(model(v));
    let f = fm.get_freq();
    fm.set_starred(ST.with(|s| s.borrow().presets.iter().any(|(pf, _)| *pf == f)));
}

/// ui.json: the Nura app's settings file. Soft-mute is on by default, as the
/// stock Samsung radio turns it on (doc 28)
fn cfg_bool(key: &str, default: bool) -> bool {
    ST.with(|s| s.borrow().cfg[key].as_bool().unwrap_or(default))
}
fn cfg_set(key: &str, v: impl Into<Value>) {
    let c = ST.with(|s| {
        let mut s = s.borrow_mut();
        if !s.cfg.is_object() {
            s.cfg = json!({});
        }
        s.cfg[key] = v.into();
        s.cfg.clone()
    });
    save_json("ui.json", &c);
}

fn load_theme(ui: &FmWindow) -> Option<std::time::SystemTime> {
    let p = theme_file::path();
    let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
    if let Ok(text) = std::fs::read_to_string(&p) {
        theme::import(&ui.global::<Theme>(), &text);
    }
    Some(t)
}

fn main() -> Result<(), slint::PlatformError> {
    // the shell runs on KMS and its SLINT_BACKEND reaches the apps it starts:
    // here it would ask for KMS too and quit at once. This app is a Wayland window
    std::env::remove_var("SLINT_BACKEND");
    std::env::remove_var("SLINT_KMS_ROTATION");
    // the shell's compositor finds the window by this id (set before the
    // window exists)
    slint::BackendSelector::new().backend_name("winit".into()).select()?;
    if let Err(e) = slint::set_xdg_app_id("org.cheipos.fm") {
        eprintln!("cheip-fm: app id: {e}");
    }
    let ui = FmWindow::new()?;

    // the style changed in Settings: follow it (one small stat a second)
    let seen = RefCell::new(load_theme(&ui));
    let follow = slint::Timer::default();
    let w = ui.as_weak();
    follow.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(ui) = w.upgrade() else { return };
        let now = std::fs::metadata(theme_file::path()).and_then(|m| m.modified()).ok();
        if now.is_some() && now != *seen.borrow() {
            *seen.borrow_mut() = load_theme(&ui);
        }
    });

    let presets: Vec<(i32, String)> = load_json("presets.json")
        .as_array()
        .map(|a| a.iter().filter(|o| o.get("freq_10khz").is_some()).map(|o| (num(&o["freq_10khz"], 0), text(&o["name"]))).collect())
        .unwrap_or_default();
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.presets = presets;
        s.cfg = load_json("ui.json");
    });
    show_presets(&ui);

    // the output lease (see lease()); headphones by default, as the stock app
    let (ltx, lrx) = mpsc::channel::<String>();
    std::thread::spawn(move || lease(lrx));
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.want_output = s.cfg["output"].as_str().unwrap_or("headphones").to_string();
        s.lease = Some(ltx);
    });

    // commands: one thread, in order (a scan takes seconds, a tune ~0.5 s)
    let (tx, rx) = mpsc::channel::<Value>();
    let w = ui.as_weak();
    std::thread::spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut q = vec![first];
            q.extend(rx.try_iter());
            for c in collapse(q) {
                let long = c["cmd"] == "scan_band" || c["cmd"] == "seek" || c["cmd"] == "center_tune";
                post(&w, rpc(&c, Duration::from_secs(if long { 60 } else { 20 })));
            }
        }
    });
    // status: its own thread, so a long command never freezes the screen
    let w = ui.as_weak();
    std::thread::spawn(move || loop {
        let r = rpc(&json!({"cmd": "status"}), Duration::from_secs(4));
        let pause = if r.is_err() {
            2000
        } else if FAST.load(Ordering::Relaxed) && !panel_off() {
            150
        } else {
            1000
        };
        post(&w, r);
        std::thread::sleep(Duration::from_millis(pause));
    });
    let _ = tx.send(json!({"cmd": "list_outputs"}));

    let fm = ui.global::<Fm>();
    let send = {
        let tx = tx.clone();
        move |v: Value| {
            let _ = tx.send(v);
        }
    };
    let power_on = {
        let send = send.clone();
        move |ui: &FmWindow, f: i32| {
            toast(ui, if ui.global::<Fm>().get_antenna() { "Ligando…" } else { "Sem fone: ele é a antena. Ligando mesmo assim…" });
            send(json!({"cmd": "power_on", "freq_10khz": f, "audio": true}));
            send(json!({"cmd": "set_softmute", "enabled": cfg_bool("softmute", true)}));
        }
    };

    let (s, w, on) = (send.clone(), ui.as_weak(), power_on.clone());
    fm.on_power(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Fm>();
        if g.get_powered() {
            s(json!({"cmd": "power_off"}));
        } else {
            on(&ui, g.get_freq());
        }
    });
    let (s, w, on) = (send.clone(), ui.as_weak(), power_on.clone());
    fm.on_tune(move |f| {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Fm>();
        g.set_freq(f);
        if g.get_powered() {
            ST.with(|x| x.borrow_mut().tuning_to = Some((f, Instant::now())));
            g.set_tuning(true);
            s(json!({"cmd": "tune", "freq_10khz": f}));
        } else {
            on(&ui, f);
        }
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_seek(move |dir| {
        let Some(ui) = w.upgrade() else { return };
        if !ui.global::<Fm>().get_powered() {
            toast(&ui, "Ligue o rádio para buscar");
            return;
        }
        s(json!({"cmd": "seek", "dir": dir.as_str()}));
    });
    let s = send.clone();
    fm.on_volume(move |v| s(json!({"cmd": "set_volume", "volume": (v * 100.0).round() as i32})));
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_mute(move || {
        let Some(ui) = w.upgrade() else { return };
        s(json!({"cmd": "set_mute", "muted": !ui.global::<Fm>().get_muted()}));
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_scan(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Fm>();
        if g.get_scanning() {
            s(json!({"cmd": "scan_abort"}));
        } else if !g.get_powered() {
            toast(&ui, "Ligue o rádio para varrer a banda");
        } else {
            g.set_tab(1);
            s(json!({"cmd": "scan_band", "step_10khz": g.get_step()}));
        }
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_record(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Fm>();
        if g.get_rec() {
            s(json!({"cmd": "record_stop"}));
            toast(&ui, "Gravação salva");
        } else if !g.get_powered() {
            toast(&ui, "Ligue o rádio para gravar");
        } else {
            s(json!({"cmd": "record_start"}));
        }
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_center_tune(move || {
        let Some(ui) = w.upgrade() else { return };
        if !ui.global::<Fm>().get_powered() {
            toast(&ui, "Ligue o rádio para medir");
            return;
        }
        toast(&ui, "Medindo −50 / 0 / +50 kHz…");
        s(json!({"cmd": "center_tune"}));
    });
    let s = send.clone();
    fm.on_refresh_sinks(move || s(json!({"cmd": "list_outputs"})));
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_pick_sink(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let Some(id) = ST.with(|x| x.borrow().outputs.get(i.max(0) as usize).cloned()) else { return };
        cfg_set("output", id.clone());
        ST.with(|x| x.borrow_mut().want_output = id.clone());
        route(ui.global::<Fm>().get_antenna());
        if id == "headphones" && !ui.global::<Fm>().get_antenna() {
            toast(&ui, "Conecte o fone: até lá o som sai no alto-falante");
        }
        s(json!({"cmd": "list_outputs"}));
    });
    let s = send.clone();
    fm.on_dsp_set(move |k, on| {
        let mut c = json!({"cmd": "set_dsp"});
        c[k.as_str()] = json!(on);
        s(c);
    });
    let s = send.clone();
    fm.on_highcut(move |v| s(json!({"cmd": "set_dsp", "highcut_auto": false, "highcut_hz": (3000.0 + v * 12000.0).round() as i32})));
    let s = send.clone();
    fm.on_nr_set(move |v| s(json!({"cmd": "set_dsp", "nr": true, "nr_strength": (v * 100.0).round() as i32})));
    let s = send.clone();
    fm.on_bal_set(move |v| s(json!({"cmd": "set_balance", "balance": ((v - 0.5) * 200.0).round() as i32})));
    let s = send.clone();
    fm.on_eq_pick(move |i| {
        if let Some(p) = EQ_PRESETS.get(i as usize) {
            s(json!({"cmd": "set_eq", "preset": p}));
        }
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_eq_band(move |i, v| {
        let Some(ui) = w.upgrade() else { return };
        let mut db: Vec<f64> = ST.with(|x| x.borrow().eq.iter().map(|b| (*b as f64) * 24.0 - 12.0).collect());
        if db.len() != 6 {
            db = vec![0.0; 6];
        }
        db[(i as usize).min(5)] = ((v as f64 * 24.0 - 12.0) * 2.0).round() / 2.0;
        let db32: Vec<f32> = db.iter().map(|d| *d as f32).collect();
        ui.global::<Fm>().set_eq_path(eq_path(&db32).into());
        s(json!({"cmd": "set_eq", "preset": "custom", "bands": db}));
    });
    let s = send.clone();
    fm.on_profile_pick(move |i| {
        if let Some(p) = PROFILES.get(i as usize) {
            s(json!({"cmd": "set_profile", "profile": p}));
        } else {
            // the stock Samsung radio's thresholds, read from its HCI log (doc 28):
            // balanced, with noise 240 instead of 176
            s(json!({"cmd": "set_profile", "profile": "balanced"}));
            s(json!({"cmd": "set_rf_tuning", "cfo_th": 1500, "pilot_th": 400, "noise_th": 240}));
        }
    });
    let s = send.clone();
    fm.on_if_set(move |v| s(json!({"cmd": "set_if_shift", "if_khz": (80.0 + v * 80.0).round() as i32})));
    let s = send.clone();
    fm.on_att_set(move |v| s(json!({"cmd": "set_rf_atten", "atten_db": (((-6.0 + v * 48.0) / 6.0).round() * 6.0) as i32})));
    let s = send.clone();
    fm.on_snr_set(move |v| s(json!({"cmd": "set_seek", "min_snr": (v * 30.0).round() as i32})));
    let s = send.clone();
    fm.on_softmute_set(move |on| {
        cfg_set("softmute", on);
        s(json!({"cmd": "set_softmute", "enabled": on}));
    });
    let s = send.clone();
    fm.on_af_auto_set(move |on| s(json!({"cmd": "af", "action": if on { "on" } else { "off" }})));
    let s = send.clone();
    fm.on_af_jump(move || s(json!({"cmd": "af", "action": "jump"})));
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_region_pick(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let (region, de) = REGIONS[(i as usize).min(3)];
        s(json!({"cmd": "set_region", "region": region, "deemphasis_us": de}));
        let g = ui.global::<Fm>();
        s(json!({"cmd": "set_rds", "enabled": g.get_rds_on(), "af": g.get_af_on(), "type": if i == 2 { 1 } else { 0 }}));
    });
    let s = send.clone();
    fm.on_amode_pick(move |i| {
        let mode = ["auto", "stereo", "mono"][(i as usize).min(2)];
        s(json!({"cmd": "set_audio_mode", "mode": mode}));
    });
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_rds_set(move |on, af| {
        let Some(ui) = w.upgrade() else { return };
        s(json!({"cmd": "set_rds", "enabled": on, "af": af, "type": if ui.global::<Fm>().get_region() == 2 { 1 } else { 0 }}));
    });
    let s = send.clone();
    fm.on_direct_mix_set(move |on| s(json!({"cmd": "set_direct_mix", "enabled": on, "gain": 24})));
    let s = send.clone();
    fm.on_wide_set(move |on| s(json!({"cmd": "set_wide_band", "enabled": on})));
    let (s, w) = (send.clone(), ui.as_weak());
    fm.on_sleep_pick(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let m = [0, 15, 30, 60][(i as usize).min(3)];
        s(json!({"cmd": "sleep", "minutes": m}));
        toast(&ui, &if m == 0 { "Timer desligado".to_string() } else { format!("O rádio desliga em {m} min") });
    });
    let w = ui.as_weak();
    fm.on_star(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Fm>();
        let f = g.get_freq();
        let ps = g.get_ps().to_string();
        let added = ST.with(|x| {
            let p = &mut x.borrow_mut().presets;
            if let Some(i) = p.iter().position(|(pf, _)| *pf == f) {
                p.remove(i);
                false
            } else {
                p.push((f, if ps.is_empty() { format!("{} FM", mhz(f)) } else { ps }));
                true
            }
        });
        presets_save();
        show_presets(&ui);
        toast(&ui, if added { "Guardada nas favoritas" } else { "Removida das favoritas" });
    });
    let w = ui.as_weak();
    fm.on_unstar(move |f| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|x| x.borrow_mut().presets.retain(|(pf, _)| *pf != f));
        presets_save();
        show_presets(&ui);
    });

    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_keeps_newest_slider_values_in_order() {
        let q = vec![
            json!({"cmd": "tune", "freq_10khz": 9000}),
            json!({"cmd": "set_volume", "volume": 10}),
            json!({"cmd": "seek", "dir": "up"}),
            json!({"cmd": "tune", "freq_10khz": 9100}),
            json!({"cmd": "set_volume", "volume": 20}),
            json!({"cmd": "set_dsp", "nr": true}),
            json!({"cmd": "set_dsp", "agc": false}),
        ];
        let out = collapse(q);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["cmd"], "seek");
        assert_eq!(out[1]["freq_10khz"], 9100);
        assert_eq!(out[2]["volume"], 20);
        // different DSP switches are all kept
        assert_eq!(out[3]["nr"], true);
        assert_eq!(out[4]["agc"], false);
    }

    #[test]
    fn mhz_has_one_decimal() {
        assert_eq!(mhz(10430), "104.3");
        assert_eq!(mhz(8800), "88.0");
    }

    #[test]
    fn regions_round_trip() {
        for (i, (r, d)) in REGIONS.iter().enumerate() {
            assert_eq!(region_index(*r, *d), i as i32);
        }
    }

    #[test]
    fn headphones_fall_back_to_the_speaker_without_the_jack() {
        assert_eq!(effective_output("headphones", false), "speaker");
        assert_eq!(effective_output("headphones", true), "headphones");
        assert_eq!(effective_output("bt:AA:BB:CC:DD:EE:FF", false), "bt:AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn eq_curve_spans_the_box() {
        let p = eq_path(&[12.0, 0.0, 0.0, 0.0, 0.0, -12.0]);
        assert!(p.starts_with("M 0 5.0"));
        assert!(p.ends_with("L 600 95.0"));
    }
}
