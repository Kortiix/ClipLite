// ClipLite: lightweight game clipper. Records with the GPU encoder into a rolling
// buffer; the clip key saves the last N seconds. Uses ffmpeg (bundled next to the exe or on PATH).
#![windows_subsystem = "windows"]

use eframe::egui;
use global_hotkey::{
    hotkey::{Code, HotKey},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LENGTHS: [u32; 5] = [15, 30, 60, 120, 300];
const FPS_OPTS: [u32; 2] = [30, 60];
const MBPS_OPTS: [u32; 4] = [8, 16, 25, 40];
const KEYS: [u8; 5] = [6, 7, 8, 9, 10];

#[derive(Clone)]
struct Config {
    seconds: u32,
    fps: u32,
    mbps: u32,
    key: u8,
    audio: String,
}

impl Default for Config {
    fn default() -> Self {
        Config { seconds: 60, fps: 60, mbps: 16, key: 8, audio: String::new() }
    }
}

impl Config {
    fn load() -> Self {
        let mut c = Config::default();
        if let Ok(text) = fs::read_to_string(config_path()) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim();
                    match k.trim() {
                        "seconds" => c.seconds = v.parse().unwrap_or(c.seconds),
                        "fps" => c.fps = v.parse().unwrap_or(c.fps),
                        "mbps" => c.mbps = v.parse().unwrap_or(c.mbps),
                        "key" => c.key = v.parse().unwrap_or(c.key),
                        "audio" => c.audio = v.to_string(),
                        _ => {}
                    }
                }
            }
        }
        c
    }

    fn save(&self) {
        let p = config_path();
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let text = format!(
            "seconds={}\nfps={}\nmbps={}\nkey={}\naudio={}\n",
            self.seconds, self.fps, self.mbps, self.key, self.audio
        );
        let _ = fs::write(p, text);
    }
}

fn config_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("ClipLite").join("config.txt")
}

fn clips_dir() -> PathBuf {
    dirs::video_dir().unwrap_or_else(|| PathBuf::from(".")).join("ClipLite")
}

fn buf_dir() -> PathBuf {
    std::env::temp_dir().join("ClipLiteBuffer")
}

fn ffmpeg_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("ffmpeg.exe");
            if local.exists() {
                return local;
            }
        }
    }
    PathBuf::from("ffmpeg")
}

// Stops a console window from flashing up for each ffmpeg call on Windows.
fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn key_code(k: u8) -> Code {
    match k {
        6 => Code::F6,
        7 => Code::F7,
        8 => Code::F8,
        9 => Code::F9,
        _ => Code::F10,
    }
}

fn list_audio_devices() -> Vec<String> {
    let mut out = vec![String::new()]; // empty = no sound
    let result = no_window(Command::new(ffmpeg_path()).args([
        "-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy",
    ]))
    .output();
    if let Ok(o) = result {
        let text = String::from_utf8_lossy(&o.stderr).to_string();
        for line in text.lines() {
            if let Some(end) = line.find("(audio)") {
                let head = &line[..end];
                if let (Some(a), Some(b)) = (head.find('"'), head.rfind('"')) {
                    if a < b {
                        out.push(head[a + 1..b].to_string());
                    }
                }
            }
        }
    }
    out
}

fn start_recording(cfg: &Config) -> Option<Child> {
    let buf = buf_dir();
    let _ = fs::remove_dir_all(&buf);
    fs::create_dir_all(&buf).ok()?;
    let clips = clips_dir();
    fs::create_dir_all(&clips).ok()?;
    let log = File::create(clips.join("ffmpeg.log")).ok()?;

    let mut cmd = Command::new(ffmpeg_path());
    cmd.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"]);
    cmd.arg(format!("ddagrab=framerate={}", cfg.fps));
    if !cfg.audio.is_empty() {
        cmd.args(["-thread_queue_size", "1024", "-f", "dshow", "-i"]);
        cmd.arg(format!("audio={}", cfg.audio));
    }
    cmd.args(["-c:v", "h264_nvenc", "-preset", "p1", "-b:v"]);
    cmd.arg(format!("{}M", cfg.mbps));
    cmd.arg("-g").arg((cfg.fps * 2).to_string());
    if !cfg.audio.is_empty() {
        cmd.args(["-c:a", "aac", "-b:a", "160k"]);
    }
    cmd.args(["-f", "segment", "-segment_time", "2", "-segment_wrap"]);
    cmd.arg((cfg.seconds / 2 + 10).to_string());
    cmd.args(["-reset_timestamps", "1"]);
    cmd.arg(buf.join("seg%03d.ts"));
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::from(log));
    no_window(&mut cmd).spawn().ok()
}

fn stop_recording(child: &mut Child) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"q");
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn save_clip(seconds: u32) -> Result<PathBuf, String> {
    let buf = buf_dir();
    let mut segs: Vec<(SystemTime, PathBuf)> = fs::read_dir(&buf)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map_or(false, |x| x == "ts"))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    segs.sort_by_key(|(t, _)| *t);
    segs.pop(); // newest segment may still be being written
    let keep = (seconds / 2 + 1) as usize;
    let start = segs.len().saturating_sub(keep);
    let chosen: Vec<PathBuf> = segs[start..].iter().map(|(_, p)| p.clone()).collect();
    if chosen.is_empty() {
        return Err("Nothing recorded yet".into());
    }

    let list = buf.join("list.txt");
    let text: String = chosen
        .iter()
        .map(|p| {
            let s = p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
            format!("file '{}'\n", s)
        })
        .collect();
    fs::write(&list, text).map_err(|e| e.to_string())?;

    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let out = clips_dir().join(format!("clip_{}.mp4", secs));
    let status = no_window(Command::new(ffmpeg_path()).args([
        "-loglevel", "error", "-f", "concat", "-safe", "0", "-i",
    ]))
    .arg(&list)
    .args(["-c", "copy"])
    .arg(&out)
    .status()
    .map_err(|e| e.to_string())?;

    if status.success() {
        Ok(out)
    } else {
        Err("ffmpeg failed, see ffmpeg.log in the ClipLite folder".into())
    }
}

fn open_file(p: &Path) {
    let _ = no_window(Command::new("explorer").arg(p)).spawn();
}

struct App {
    cfg: Config,
    draft: Config,
    child: Option<Child>,
    paused: bool,
    hotkeys: Option<GlobalHotKeyManager>,
    hotkey: Option<HotKey>,
    devices: Vec<String>,
    clips: Vec<PathBuf>,
    selected: Option<usize>,
    status: String,
    last_restart: Instant,
}

impl App {
    fn new() -> Self {
        let cfg = Config::load();
        let mut app = App {
            draft: cfg.clone(),
            cfg,
            child: None,
            paused: false,
            hotkeys: GlobalHotKeyManager::new().ok(),
            hotkey: None,
            devices: list_audio_devices(),
            clips: Vec::new(),
            selected: None,
            status: String::new(),
            last_restart: Instant::now() - Duration::from_secs(10),
        };
        app.bind_key();
        app.start();
        app.refresh();
        app
    }

    fn bind_key(&mut self) {
        if let Some(m) = &self.hotkeys {
            if let Some(old) = self.hotkey.take() {
                let _ = m.unregister(old);
            }
            let hk = HotKey::new(None, key_code(self.cfg.key));
            match m.register(hk.clone()) {
                Ok(()) => self.hotkey = Some(hk),
                Err(e) => self.status = format!("Couldn't register F{}: {}", self.cfg.key, e),
            }
        }
    }

    fn start(&mut self) {
        self.child = start_recording(&self.cfg);
        if self.child.is_none() {
            self.status = "Couldn't start recording. Is ffmpeg installed?".into();
        }
    }

    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            stop_recording(&mut c);
        }
    }

    fn save(&mut self) {
        match save_clip(self.cfg.seconds) {
            Ok(p) => {
                let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                self.status = format!("Saved {}", name);
            }
            Err(e) => self.status = e,
        }
        self.refresh();
    }

    fn refresh(&mut self) {
        let mut v: Vec<(SystemTime, PathBuf)> = fs::read_dir(clips_dir())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().map_or(false, |x| x == "mp4"))
                    .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by(|a, b| b.0.cmp(&a.0));
        self.clips = v.into_iter().map(|(_, p)| p).collect();
        self.selected = None;
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop();
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if matches!(ev.state, HotKeyState::Pressed) {
                self.save();
            }
        }

        // Restart recording if ffmpeg died, unless the user paused it.
        if !self.paused && self.last_restart.elapsed() > Duration::from_secs(5) {
            let dead = match self.child.as_mut() {
                Some(c) => matches!(c.try_wait(), Ok(Some(_))),
                None => true,
            };
            if dead {
                self.last_restart = Instant::now();
                self.start();
            }
        }

        let selected: Option<PathBuf> = self.selected.and_then(|i| self.clips.get(i).cloned());
        let mut apply = false;
        let mut pause = false;
        let mut save_now = false;
        let mut play = false;
        let mut delete = false;
        let mut open_folder = false;
        let mut open_path: Option<PathBuf> = None;

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("ClipLite");
            let state = if self.paused {
                "Paused".to_string()
            } else if self.child.is_some() {
                format!("Recording. Press F{} to save the last {} seconds", self.cfg.key, self.cfg.seconds)
            } else {
                "Not recording".to_string()
            };
            ui.label(state);
            ui.separator();

            egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Clip length");
                egui::ComboBox::from_id_source("len")
                    .selected_text(format!("{} s", self.draft.seconds))
                    .show_ui(ui, |ui| {
                        for s in LENGTHS {
                            ui.selectable_value(&mut self.draft.seconds, s, format!("{} s", s));
                        }
                    });
                ui.end_row();

                ui.label("Frame rate");
                egui::ComboBox::from_id_source("fps")
                    .selected_text(format!("{} fps", self.draft.fps))
                    .show_ui(ui, |ui| {
                        for f in FPS_OPTS {
                            ui.selectable_value(&mut self.draft.fps, f, format!("{} fps", f));
                        }
                    });
                ui.end_row();

                ui.label("Quality");
                egui::ComboBox::from_id_source("q")
                    .selected_text(format!("{} Mbps", self.draft.mbps))
                    .show_ui(ui, |ui| {
                        for m in MBPS_OPTS {
                            ui.selectable_value(&mut self.draft.mbps, m, format!("{} Mbps", m));
                        }
                    });
                ui.end_row();

                ui.label("Clip key");
                egui::ComboBox::from_id_source("key")
                    .selected_text(format!("F{}", self.draft.key))
                    .show_ui(ui, |ui| {
                        for k in KEYS {
                            ui.selectable_value(&mut self.draft.key, k, format!("F{}", k));
                        }
                    });
                ui.end_row();

                ui.label("Sound");
                let sound_text = if self.draft.audio.is_empty() {
                    "No sound".to_string()
                } else {
                    self.draft.audio.clone()
                };
                egui::ComboBox::from_id_source("snd")
                    .width(240.0)
                    .selected_text(sound_text)
                    .show_ui(ui, |ui| {
                        for d in &self.devices {
                            let label = if d.is_empty() { "No sound".to_string() } else { d.clone() };
                            ui.selectable_value(&mut self.draft.audio, d.clone(), label);
                        }
                    });
                ui.end_row();
            });

            ui.horizontal(|ui| {
                if ui.button("Apply").clicked() {
                    apply = true;
                }
                if ui.button(if self.paused { "Resume" } else { "Pause" }).clicked() {
                    pause = true;
                }
                if ui.button("Save clip now").clicked() {
                    save_now = true;
                }
            });

            ui.separator();
            ui.label("Your clips (double-click to play)");
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                for (i, p) in self.clips.iter().enumerate() {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let r = ui.selectable_label(self.selected == Some(i), name);
                    if r.clicked() {
                        self.selected = Some(i);
                    }
                    if r.double_clicked() {
                        open_path = Some(p.clone());
                    }
                }
            });

            ui.horizontal(|ui| {
                if ui.add_enabled(selected.is_some(), egui::Button::new("Play")).clicked() {
                    play = true;
                }
                if ui.add_enabled(selected.is_some(), egui::Button::new("Delete")).clicked() {
                    delete = true;
                }
                if ui.button("Open folder").clicked() {
                    open_folder = true;
                }
            });
            ui.label(self.status.clone());
        });

        if apply {
            self.cfg = self.draft.clone();
            self.cfg.save();
            self.bind_key();
            self.stop();
            self.paused = false;
            self.start();
            if self.child.is_some() {
                self.status = "Settings applied".into();
            }
        }
        if pause {
            self.paused = !self.paused;
            if self.paused {
                self.stop();
                self.status = "Paused".into();
            } else {
                self.start();
                self.status = "Recording".into();
            }
        }
        if save_now {
            self.save();
        }
        if let Some(p) = open_path.or(if play { selected.clone() } else { None }) {
            open_file(&p);
        }
        if delete {
            if let Some(p) = &selected {
                let _ = fs::remove_file(p);
                self.status = "Deleted".into();
                self.refresh();
            }
        }
        if open_folder {
            open_file(&clips_dir());
        }

        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([440.0, 560.0])
            .with_title("ClipLite"),
        ..Default::default()
    };
    eframe::run_native(
        "ClipLite",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
