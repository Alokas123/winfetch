//! winfetch — an animated 3D "fetch" tool for Windows, written in pure std Rust.
//!
//! Takes an ASCII logo (built-in Windows flag, or `--logo FILE`), turns every
//! non-space character into a 3D point whose Z height comes from the character's
//! visual density, and renders the rotating point cloud (Y-axis spin + gentle
//! X-axis wobble) as a z-buffered, shaded point cloud next to a live system
//! info panel. No external crates: Windows APIs are called through direct
//! `extern "system"` FFI declarations.
//!
//! Requires a terminal with ANSI escape support — Windows Terminal is
//! recommended (recent ConHost with VT processing also works).

use std::env;
use std::fs;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

const HELP: &str = r#"winfetch — animated 3D system fetch for Windows (pure std Rust, no crates)

USAGE:
    winfetch [OPTIONS]

OPTIONS:
    --frames N        Render N frames, then exit.
                      --frames 1 prints a single static frame (fastfetch style).
    --duration SECS   Animate for SECS seconds, then exit.
    --logo FILE       Use a custom ASCII logo file instead of the built-in
                      Windows logo.
    -h, --help        Show this help and exit.

NOTES:
    Without options, winfetch animates until ESC or Ctrl+C is pressed.
    Animation uses ANSI escape codes and needs a modern terminal:
    Windows Terminal is recommended (recent ConHost also works).
    Env: WINFETCH_COLS / WINFETCH_ROWS override the detected terminal size.

EXAMPLES:
    winfetch                  animate until ESC
    winfetch --frames 1       print one static frame (e.g. from a shell profile)
    winfetch --duration 10    animate for 10 seconds
    winfetch --logo art.txt   spin a custom ASCII logo
"#;

#[derive(Default)]
struct Config {
    frames: Option<u64>,
    duration: Option<f64>,
    logo_path: Option<String>,
    help: bool,
}

/// Fetch the value for an option, either inline (`--opt=value`) or the next arg.
fn opt_value(args: &[String], i: &mut usize, inline: Option<String>, name: &str) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("option '{name}' requires a value"))
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    // args_os + to_string_lossy: never panic on non-UTF8 command lines.
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].clone();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match name.as_str() {
            "--frames" => {
                let v = opt_value(&args, &mut i, inline, "--frames")?;
                cfg.frames = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid --frames value '{v}' (expected a whole number)"))?,
                );
            }
            "--duration" => {
                let v = opt_value(&args, &mut i, inline, "--duration")?;
                let d = v
                    .parse::<f64>()
                    .map_err(|_| format!("invalid --duration value '{v}' (expected seconds)"))?;
                if d < 0.0 {
                    return Err("--duration must be >= 0".to_string());
                }
                cfg.duration = Some(d);
            }
            "--logo" => {
                cfg.logo_path = Some(opt_value(&args, &mut i, inline, "--logo")?);
            }
            "-h" | "--help" => cfg.help = true,
            other => return Err(format!("unknown option '{other}'")),
        }
        i += 1;
    }
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Built-in logo: a ~15-line, ~70-column stylized waving Windows flag.
// Four panes (':' borders, '#' fill) with a per-row sine shift for the wave.
// ---------------------------------------------------------------------------

const WINDOWS_LOGO: &str = r#"      :::::::::::::::::::::::::::::    :::::::::::::::::::::::::::::
       :###########################:    :###########################:
        :###########################:    :###########################:
         :###########################:    :###########################:
         :###########################:    :###########################:
         :###########################:    :###########################:
        :::::::::::::::::::::::::::::    :::::::::::::::::::::::::::::
       .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .  .
     :::::::::::::::::::::::::::::    :::::::::::::::::::::::::::::
    :###########################:    :###########################:
   :###########################:    :###########################:
   :###########################:    :###########################:
   :###########################:    :###########################:
    :###########################:    :###########################:
     :::::::::::::::::::::::::::::    :::::::::::::::::::::::::::::"#;

/// Visual density of a character -> Z height (space = 0, dense chars = higher).
fn density(c: char) -> f32 {
    match c {
        ' ' => 0.0,
        '.' => 0.25,
        ',' => 0.35,
        ':' => 0.45,
        ';' => 0.5,
        'c' | 'l' => 0.65,
        _ => 0.75,
    }
}

/// Load the logo lines from a file, or the built-in logo. Tolerates non-UTF8.
fn load_logo(path: Option<&str>) -> Result<Vec<String>, String> {
    match path {
        Some(p) => {
            let bytes = fs::read(p).map_err(|e| format!("cannot read logo file '{p}': {e}"))?;
            let text = String::from_utf8_lossy(&bytes);
            Ok(text.lines().map(|l| l.trim_end().to_string()).collect())
        }
        None => Ok(WINDOWS_LOGO.lines().map(str::to_string).collect()),
    }
}

// ---------------------------------------------------------------------------
// Logo -> 3D point cloud
// ---------------------------------------------------------------------------

struct Point {
    x: f32,
    y: f32,
    z: f32,
}

struct Cloud {
    points: Vec<Point>,
    /// max sqrt(x^2 + z^2) after centering: horizontal sweep radius.
    radius: f32,
    /// max |y| after centering.
    half_h: f32,
}

impl Cloud {
    fn build(lines: &[String]) -> Cloud {
        // Z is exaggerated so the density relief is visible next to column-sized X/Y.
        const Z_SCALE: f32 = 12.0;

        let mut raw: Vec<Point> = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                if ch == ' ' || ch == '\t' {
                    continue; // only non-space characters become points
                }
                raw.push(Point {
                    x: col as f32,
                    y: row as f32,
                    z: density(ch) * Z_SCALE,
                });
            }
        }
        if raw.is_empty() {
            return Cloud {
                points: Vec::new(),
                radius: 1.0,
                half_h: 1.0,
            };
        }

        // Center the cloud on its bounding box so it spins around its middle.
        let mut min_x = f32::MAX;
        let mut max_x = f32::MIN;
        let mut min_y = f32::MAX;
        let mut max_y = f32::MIN;
        let mut min_z = f32::MAX;
        let mut max_z = f32::MIN;
        for p in &raw {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
            min_z = min_z.min(p.z);
            max_z = max_z.max(p.z);
        }
        let cx = (min_x + max_x) * 0.5;
        let cy = (min_y + max_y) * 0.5;
        let cz = (min_z + max_z) * 0.5;

        let mut points = Vec::with_capacity(raw.len());
        let mut radius = 0.0f32;
        let mut half_h = 0.0f32;
        for p in &raw {
            let (x, y, z) = (p.x - cx, p.y - cy, p.z - cz);
            radius = radius.max((x * x + z * z).sqrt());
            half_h = half_h.max(y.abs());
            points.push(Point { x, y, z });
        }
        Cloud {
            points,
            radius: radius.max(0.001),
            half_h: half_h.max(0.001),
        }
    }
}

// ---------------------------------------------------------------------------
// System information (shared; platform details live in `mod sys`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SysInfo {
    user: String,
    host: String,
    os: String,
    cpu: String,
    /// (total, available) physical memory in bytes; None when unavailable.
    ram: Option<(u64, u64)>,
    uptime_secs: u64,
}

fn collect_info() -> SysInfo {
    SysInfo {
        user: sys::user(),
        host: sys::host(),
        os: sys::os(),
        cpu: sys::cpu(),
        ram: sys::memory_info(),
        uptime_secs: sys::uptime_secs(),
    }
}

/// Terminal size in characters, with an env override (handy for testing).
fn terminal_size() -> (u16, u16) {
    let cols = env::var("WINFETCH_COLS").ok().and_then(|v| v.parse::<u16>().ok());
    let rows = env::var("WINFETCH_ROWS").ok().and_then(|v| v.parse::<u16>().ok());
    match (cols, rows) {
        (Some(c), Some(r)) => (c.max(1), r.max(1)),
        _ => sys::terminal_size(),
    }
}

fn to_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

fn format_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// Truncate to `max` characters, appending "..." when cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max <= 3 {
        return s.chars().take(max).collect();
    }
    let mut out: String = s.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Luminance ramp, dimmest to brightest.
const RAMP: &[u8] = b".,-~:;=!*#$@";

const LOGO_COLOR: &str = "\x1b[36m"; // cyan
const RESET: &str = "\x1b[0m";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// How far the X-axis wobble tilts the cloud (radians).
const WOBBLE_AMPLITUDE: f32 = 0.25;
/// Widest the info panel is allowed to get (columns).
const MAX_PANEL_W: usize = 44;

#[derive(Clone, Copy)]
enum Style {
    Header,
    Normal,
    Dim,
}

struct PanelLine {
    text: String,
    style: Style,
}

struct Panel {
    lines: Vec<PanelLine>,
    width: usize,
}

/// Build the info panel lines. Returns an empty panel on narrow terminals.
fn build_panel(info: &SysInfo, animating: bool, term_w: usize) -> Panel {
    // Only show the panel when the terminal is wide enough to leave the logo room.
    if term_w < 60 {
        return Panel {
            lines: Vec::new(),
            width: 0,
        };
    }
    let max_w = MAX_PANEL_W.min(term_w.saturating_sub(24)).max(20);

    let ram = match info.ram {
        Some((total, avail)) => {
            let used = total.saturating_sub(avail);
            let pct = used.saturating_mul(100).checked_div(total).unwrap_or(0);
            format!("{:.1} / {:.1} GiB ({pct}%)", to_gib(used), to_gib(total))
        }
        None => "unknown".to_string(),
    };

    let mut raw: Vec<(String, Style)> = vec![
        (format!("{}@{}", info.user, info.host), Style::Header),
        (String::new(), Style::Normal), // separator, filled in below
        (format!("{:<8}{}", "OS:", info.os), Style::Normal),
        (format!("{:<8}{}", "CPU:", info.cpu), Style::Normal),
        (format!("{:<8}{}", "RAM:", ram), Style::Normal),
        (format!("{:<8}{}", "Uptime:", format_uptime(info.uptime_secs)), Style::Normal),
    ];
    if animating {
        raw.push((String::new(), Style::Normal));
        raw.push(("Press ESC to quit".to_string(), Style::Dim));
    }

    let natural = raw.iter().map(|(t, _)| t.chars().count()).max().unwrap_or(0);
    let width = natural.clamp(8, max_w);

    let mut lines: Vec<PanelLine> = Vec::with_capacity(raw.len());
    for (i, (text, style)) in raw.into_iter().enumerate() {
        let text = if i == 1 {
            // Separator matches the (possibly truncated) header width.
            let header_w = lines.first().map(|l| l.text.chars().count()).unwrap_or(0);
            "-".repeat(header_w)
        } else {
            truncate(&text, width)
        };
        lines.push(PanelLine { text, style });
    }
    Panel { lines, width }
}

/// Everything that changes from frame to frame, bundled for `Renderer::render`.
#[derive(Clone, Copy)]
struct Frame<'a> {
    cloud: &'a Cloud,
    info: &'a SysInfo,
    angle_y: f32,
    wobble: f32,
    size: (u16, u16),
    size_changed: bool,
    animating: bool,
}

struct Renderer {
    w: usize,
    h: usize,
    cells: Vec<u8>,
    zbuf: Vec<f32>,
    /// Scratch space for rotated points, reused every frame.
    rot: Vec<(f32, f32, f32)>,
}

impl Renderer {
    fn new() -> Renderer {
        Renderer {
            w: 0,
            h: 0,
            cells: Vec::new(),
            zbuf: Vec::new(),
            rot: Vec::new(),
        }
    }

    fn resize(&mut self, w: usize, h: usize) {
        if w != self.w || h != self.h {
            self.w = w;
            self.h = h;
            self.cells = vec![b' '; w * h];
            self.zbuf = vec![f32::NEG_INFINITY; w * h];
        }
    }

    /// Render one frame and return it as a single string (one write() call).
    fn render(&mut self, f: &Frame) -> String {
        let Frame {
            cloud,
            info,
            angle_y,
            wobble,
            size,
            size_changed,
            animating,
        } = *f;
        // Clamp to sane bounds; tiny terminals get minimum layout geometry below.
        let w = (size.0 as usize).clamp(1, 500);
        let h = (size.1 as usize).clamp(1, 200);
        self.resize(w, h);
        self.rot.clear();
        self.rot.reserve(cloud.points.len());

        // ----- info panel geometry -----
        let panel = build_panel(info, animating, w);
        let panel_shown = !panel.lines.is_empty();
        let panel_x = if panel_shown { w - panel.width - 1 } else { w };
        // Logo points are clipped at the panel edge (off-screen points are skipped).
        let plot_w = if panel_shown { panel_x } else { w };
        let panel_row0 = h.saturating_sub(panel.lines.len()) / 2;

        // ----- layout (minimums keep tiny terminals sane) -----
        let layout_w = w.max(40) as f32;
        let layout_h = h.max(12) as f32;
        let logo_area = if panel_shown {
            (panel_x as f32 - 2.0).max(8.0)
        } else {
            (layout_w - 2.0).max(8.0)
        };
        // Worst-case vertical half-extent: the wobble swaps some Z into Y.
        let vert_half = cloud.half_h + cloud.radius * WOBBLE_AMPLITUDE.sin();
        let scale = (logo_area / (2.0 * cloud.radius))
            .min((layout_h - 2.0).max(4.0) / (2.0 * vert_half))
            .max(0.05);
        let cx = logo_area * 0.5;
        let cy = h as f32 * 0.5;

        // ----- rotate all points: Y-axis spin, then gentle X-axis wobble -----
        let (sin_y, cos_y) = angle_y.sin_cos();
        let (sin_x, cos_x) = wobble.sin_cos();
        let mut z_min = f32::MAX;
        let mut z_max = f32::MIN;
        for p in &cloud.points {
            let x1 = p.x * cos_y + p.z * sin_y;
            let z1 = -p.x * sin_y + p.z * cos_y;
            let y2 = p.y * cos_x - z1 * sin_x;
            let z2 = p.y * sin_x + z1 * cos_x;
            z_min = z_min.min(z2);
            z_max = z_max.max(z2);
            self.rot.push((x1, y2, z2));
        }

        // ----- rasterize into the cell grid with a z-buffer -----
        for c in self.cells.iter_mut() {
            *c = b' ';
        }
        for z in self.zbuf.iter_mut() {
            *z = f32::NEG_INFINITY;
        }
        let z_span = (z_max - z_min).max(0.0001);
        for &(x1, y2, z2) in &self.rot {
            let sx = (cx + x1 * scale).round() as i32;
            let sy = (cy + y2 * scale).round() as i32;
            if sx < 0 || sy < 0 || sx >= plot_w as i32 || sy >= h as i32 {
                continue; // skip off-screen points
            }
            let idx = sy as usize * w + sx as usize;
            if z2 > self.zbuf[idx] {
                self.zbuf[idx] = z2;
                // Brighter = larger Z after rotation; normalized per frame.
                let t = ((z2 - z_min) / z_span).clamp(0.0, 1.0);
                let ramp_idx = (t * (RAMP.len() - 1) as f32).round() as usize;
                self.cells[idx] = RAMP[ramp_idx.min(RAMP.len() - 1)];
            }
        }

        // ----- emit the whole frame as one buffer -----
        // Rows are joined with CR + cursor-down (no 0x0A byte), so even std's
        // line-buffered stdout performs a single write() per frame: no flicker.
        let mut out = String::with_capacity(w * h + 256);
        if animating {
            out.push_str("\x1b[H"); // cursor home
            if size_changed {
                out.push_str("\x1b[J"); // erase leftovers after a resize
            }
        }
        for y in 0..h {
            if y > 0 {
                out.push_str(if animating { "\r\x1b[B" } else { "\r\n" });
            }
            let row = y * w;
            out.push_str(LOGO_COLOR);
            for x in 0..plot_w {
                out.push(self.cells[row + x] as char);
            }
            out.push_str(RESET);
            if panel_shown {
                if y >= panel_row0 && y < panel_row0 + panel.lines.len() {
                    let line = &panel.lines[y - panel_row0];
                    match line.style {
                        Style::Header => out.push_str("\x1b[1m\x1b[93m"), // bold bright yellow
                        Style::Dim => out.push_str("\x1b[2m"),
                        Style::Normal => {}
                    }
                    out.push_str(&line.text);
                    out.push_str(RESET);
                    let used = panel_x + line.text.chars().count();
                    for _ in used..w {
                        out.push(' ');
                    }
                } else {
                    for _ in panel_x..w {
                        out.push(' ');
                    }
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

/// Write a whole frame in one call and flush (avoids flicker).
fn write_frame(out: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    out.write_all(bytes)
        .and_then(|_| out.flush())
        .map_err(|e| format!("failed to write frame: {e}"))
}

fn run(cfg: &Config) -> Result<(), String> {
    sys::enable_virtual_terminal();
    sys::install_ctrl_handler();

    let lines = load_logo(cfg.logo_path.as_deref())?;
    let cloud = Cloud::build(&lines);
    if cloud.points.is_empty() {
        eprintln!("winfetch: warning: logo has no plottable characters (all spaces?)");
    }

    // --frames 1 (without --duration) = one static frame, like fastfetch at startup.
    let static_mode = cfg.frames == Some(1) && cfg.duration.is_none();
    let animating = !static_mode;

    // Live info, refreshed about once per second on a background thread so the
    // animation never hitches on slow queries (cmd.exe, wmic, reg, ...).
    let info = Arc::new(Mutex::new(collect_info()));
    if animating {
        let shared = Arc::clone(&info);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(1));
            let fresh = collect_info();
            match shared.lock() {
                Ok(mut guard) => *guard = fresh,
                Err(poisoned) => *poisoned.into_inner() = fresh,
            }
        });
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    if animating {
        write_frame(&mut out, HIDE_CURSOR.as_bytes())?;
    }

    let start = Instant::now();
    let frame_time = Duration::from_millis(33); // ~30 fps
    let mut next_frame = Instant::now();
    let mut frame: u64 = 0;
    let mut angle_y: f32 = 0.0;
    let mut last_size = terminal_size();
    let mut renderer = Renderer::new();

    loop {
        if let Some(n) = cfg.frames {
            if frame >= n {
                break;
            }
        }
        if let Some(d) = cfg.duration {
            if start.elapsed().as_secs_f64() >= d {
                break;
            }
        }
        if animating && sys::esc_pressed() {
            break;
        }

        let size = terminal_size();
        let size_changed = size != last_size;
        last_size = size;

        let snapshot = match info.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let wobble = (start.elapsed().as_secs_f32() * 0.9).sin() * WOBBLE_AMPLITUDE;
        let frame_str = renderer.render(&Frame {
            cloud: &cloud,
            info: &snapshot,
            angle_y,
            wobble,
            size,
            size_changed,
            animating,
        });
        write_frame(&mut out, frame_str.as_bytes())?;

        frame += 1;
        angle_y += 0.07; // radians per frame

        next_frame += frame_time;
        let now = Instant::now();
        if next_frame > now {
            thread::sleep(next_frame - now);
        } else {
            next_frame = now; // don't try to catch up after a hitch
        }
    }

    // Restore the terminal: colors reset, cursor visible, prompt below the frame.
    if animating {
        let h = last_size.1.max(1);
        write_frame(&mut out, format!("{RESET}{SHOW_CURSOR}\x1b[{h};1H\r\n").as_bytes())?;
    } else {
        write_frame(&mut out, format!("{RESET}\r\n").as_bytes())?;
    }
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("winfetch: {e}");
            eprintln!("Try 'winfetch --help' for usage.");
            std::process::exit(2);
        }
    };
    if cfg.help {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let _ = write_frame(&mut out, HELP.as_bytes());
        return;
    }
    if let Err(e) = run(&cfg) {
        eprintln!("winfetch: {e}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Platform layer
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod sys {
    //! Windows implementation: direct FFI to kernel32/user32, no crates.

    use std::env;
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const VK_ESCAPE: i32 = 0x1B;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[repr(C)]
    #[allow(dead_code)] // some fields are layout-only; the API fills them
    #[allow(clippy::upper_case_acronyms)] // name mirrors the Win32 SDK
    pub struct COORD {
        pub x: i16,
        pub y: i16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub struct SMALL_RECT {
        pub left: i16,
        pub top: i16,
        pub right: i16,
        pub bottom: i16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub struct CONSOLE_SCREEN_BUFFER_INFO {
        pub size: COORD,
        pub cursor_position: COORD,
        pub attributes: u16,
        pub window: SMALL_RECT,
        pub max_window_size: COORD,
    }

    #[repr(C)]
    #[allow(dead_code)]
    #[allow(clippy::upper_case_acronyms)] // name mirrors the Win32 SDK
    pub struct MEMORYSTATUSEX {
        pub length: u32,
        pub memory_load: u32,
        pub total_phys: u64,
        pub avail_phys: u64,
        pub total_page_file: u64,
        pub avail_page_file: u64,
        pub total_virtual: u64,
        pub avail_virtual: u64,
        pub avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetStdHandle(nStdHandle: u32) -> *mut c_void;
        pub fn GetConsoleScreenBufferInfo(
            hConsoleOutput: *mut c_void,
            info: *mut CONSOLE_SCREEN_BUFFER_INFO,
        ) -> i32;
        pub fn GetConsoleMode(hConsoleHandle: *mut c_void, mode: *mut u32) -> i32;
        pub fn SetConsoleMode(hConsoleHandle: *mut c_void, mode: u32) -> i32;
        pub fn GlobalMemoryStatusEx(buffer: *mut MEMORYSTATUSEX) -> i32;
        pub fn GetTickCount64() -> u64;
        pub fn SetConsoleCtrlHandler(
            handler: Option<extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        pub fn WriteFile(
            hFile: *mut c_void,
            buffer: *const u8,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetAsyncKeyState(vKey: i32) -> i16;
    }

    /// Enable ANSI escape processing on the console (no-op when redirected).
    pub fn enable_virtual_terminal() {
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h.is_null() {
                return;
            }
            let mut mode: u32 = 0;
            if GetConsoleMode(h, &mut mode) != 0 {
                SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }

    /// Install a Ctrl handler that restores cursor/colors before the process dies.
    pub fn install_ctrl_handler() {
        unsafe {
            SetConsoleCtrlHandler(Some(ctrl_handler), 1);
        }
    }

    extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
        // Runs on a system thread: stick to simple Win32 calls only.
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if !h.is_null() {
                let msg = b"\x1b[0m\x1b[?25h"; // reset colors, show cursor
                let mut written: u32 = 0;
                WriteFile(
                    h,
                    msg.as_ptr(),
                    msg.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                );
            }
        }
        0 // FALSE: let the default handler terminate the process (Ctrl+C, ...)
    }

    /// (width, height) of the console window in characters; falls back to 120x40.
    pub fn terminal_size() -> (u16, u16) {
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if !h.is_null() {
                let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
                if GetConsoleScreenBufferInfo(h, &mut info) != 0 {
                    let w = info.window.right - info.window.left + 1;
                    let hgt = info.window.bottom - info.window.top + 1;
                    if w > 0 && hgt > 0 {
                        return (w as u16, hgt as u16);
                    }
                }
            }
        }
        (120, 40)
    }

    /// True while ESC is held, or was tapped since the previous check.
    pub fn esc_pressed() -> bool {
        unsafe {
            let state = GetAsyncKeyState(VK_ESCAPE) as u16;
            (state & 0x8000) != 0 || (state & 0x0001) != 0
        }
    }

    /// (total, available) physical memory in bytes.
    pub fn memory_info() -> Option<(u64, u64)> {
        unsafe {
            let mut st: MEMORYSTATUSEX = std::mem::zeroed();
            st.length = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut st) != 0 {
                Some((st.total_phys, st.avail_phys))
            } else {
                None
            }
        }
    }

    /// Seconds since boot.
    pub fn uptime_secs() -> u64 {
        unsafe { GetTickCount64() / 1000 }
    }

    pub fn user() -> String {
        env::var("USERNAME").unwrap_or_else(|_| "user".to_string())
    }

    pub fn host() -> String {
        env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string())
    }

    pub fn os() -> String {
        if let Some(out) = command_output("cmd", &["/c", "ver"]) {
            for line in out.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                // "Microsoft Windows [Version 10.0.x.y]" -> "Windows 10.0.x.y"
                if let Some(start) = t.find("[Version ") {
                    let rest = &t[start + "[Version ".len()..];
                    if let Some(end) = rest.find(']') {
                        return format!("Windows {}", &rest[..end]);
                    }
                }
                return t.to_string();
            }
        }
        "Windows (version unknown)".to_string()
    }

    pub fn cpu() -> String {
        // 1) wmic (deprecated; absent on recent Windows 11 installs)
        if let Some(out) = command_output("wmic", &["cpu", "get", "name"]) {
            for line in out.lines() {
                let t = line.trim();
                if !t.is_empty() && !t.eq_ignore_ascii_case("name") {
                    return t.to_string();
                }
            }
        }
        // 2) registry fallback (always present)
        if let Some(out) = command_output(
            "reg",
            &[
                "query",
                r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0",
                "/v",
                "ProcessorNameString",
            ],
        ) {
            for line in out.lines() {
                if line.contains("ProcessorNameString") {
                    if let Some(pos) = line.find("REG_SZ") {
                        let v = line[pos + "REG_SZ".len()..].trim();
                        if !v.is_empty() {
                            return v.to_string();
                        }
                    }
                }
            }
        }
        // 3) environment fallback
        if let Ok(v) = env::var("PROCESSOR_IDENTIFIER") {
            if !v.trim().is_empty() {
                return v;
            }
        }
        "Unknown CPU".to_string()
    }

    /// Run a command hidden (no console flash) and decode its stdout.
    fn command_output(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(decode_bytes(&out.stdout))
    }

    /// Decode command output that may be UTF-16LE (wmic) or UTF-8/ANSI.
    fn decode_bytes(bytes: &[u8]) -> String {
        if bytes.len() >= 4 && bytes.len().is_multiple_of(2) {
            let pairs = bytes.len() / 2;
            let odd_zeros = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
            if odd_zeros * 2 >= pairs {
                // Most odd bytes are zero: this is UTF-16LE text.
                let (chunks, _) = bytes.as_chunks::<2>();
                let units: Vec<u16> = chunks.iter().map(|c| u16::from_le_bytes(*c)).collect();
                return String::from_utf16_lossy(&units);
            }
        }
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(not(windows))]
mod sys {
    //! Non-Windows fallback (Linux): parse /proc so the same code compiles and
    //! runs elsewhere. Best-effort only; the primary target is Windows.

    use std::env;
    use std::fs;

    pub fn enable_virtual_terminal() {} // Unix terminals speak ANSI natively

    pub fn install_ctrl_handler() {} // default SIGINT handling applies

    pub fn terminal_size() -> (u16, u16) {
        let w = env::var("COLUMNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        let h = env::var("LINES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(40);
        (w, h)
    }

    pub fn esc_pressed() -> bool {
        // No way to poll the keyboard with std only; Ctrl+C still works.
        false
    }

    pub fn memory_info() -> Option<(u64, u64)> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let mut total = None;
        let mut avail = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total = parse_kb(rest);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail = parse_kb(rest);
            }
        }
        Some((total?, avail?))
    }

    /// Parse a /proc/meminfo value like "  16384256 kB" into bytes.
    fn parse_kb(s: &str) -> Option<u64> {
        s.split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|kb| kb * 1024)
    }

    pub fn uptime_secs() -> u64 {
        fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .map(|secs| secs as u64)
            .unwrap_or(0)
    }

    pub fn user() -> String {
        env::var("USER")
            .or_else(|_| env::var("LOGNAME"))
            .unwrap_or_else(|_| "user".to_string())
    }

    pub fn host() -> String {
        fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| env::var("HOSTNAME").ok())
            .unwrap_or_else(|| "localhost".to_string())
    }

    pub fn os() -> String {
        let name = fs::read_to_string("/proc/sys/kernel/ostype")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "Unix".to_string());
        let rel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if rel.is_empty() {
            name
        } else {
            format!("{name} {rel}")
        }
    }

    pub fn cpu() -> String {
        if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("model name") {
                    if let Some((_, value)) = rest.split_once(':') {
                        let v = value.trim();
                        if !v.is_empty() {
                            return v.to_string();
                        }
                    }
                }
            }
        }
        "Unknown CPU".to_string()
    }
}
