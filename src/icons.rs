use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use image::{imageops::FilterType, RgbaImage};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct RgbaThumb {
    pub w: u32,
    pub h: u32,
    /// Straight RGBA8 pixels (`w * h * 4`)
    pub rgba: Vec<u8>,
}

pub struct IconCache {
    desktop_icon_map: HashMap<String, String>,
    desktop_name_map: HashMap<String, String>,
    resolved: HashMap<String, RgbaThumb>,
    font: Option<FontArc>,
}

impl IconCache {
    pub fn new(font: Option<FontArc>) -> Self {
        let mut desktop_icon_map = HashMap::new();
        let mut desktop_name_map = HashMap::new();
        let mut app_dirs = vec![
            PathBuf::from("/usr/share/applications"),
            PathBuf::from("/usr/local/share/applications"),
            PathBuf::from("/var/lib/flatpak/exports/share/applications"),
        ];
        if let Ok(home) = std::env::var("HOME") {
            app_dirs.push(PathBuf::from(&home).join(".local/share/applications"));
            app_dirs.push(
                PathBuf::from(&home).join(".local/share/flatpak/exports/share/applications"),
            );
        }

        for dir in app_dirs {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                    continue;
                }
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let Ok(txt) = fs::read_to_string(&p) else {
                    continue;
                };
                let mut icon = None;
                let mut wm_class = None;
                let mut name = None;
                let mut pretty_name = None;
                let mut exec_bin = None;
                let mut in_entry = false;
                for raw_line in txt.lines() {
                    let line = raw_line.trim();
                    if line.starts_with('[') {
                        in_entry = line == "[Desktop Entry]";
                        continue;
                    }
                    if !in_entry {
                        continue;
                    }
                    if let Some(v) = line.strip_prefix("Icon=") {
                        if icon.is_none() && !v.trim().is_empty() {
                            icon = Some(v.trim().to_string());
                        }
                    } else if let Some(v) = line.strip_prefix("StartupWMClass=") {
                        wm_class = Some(v.trim().to_ascii_lowercase());
                    } else if let Some(v) = line.strip_prefix("Name=") {
                        if name.is_none() {
                            pretty_name = Some(v.trim().to_string());
                            name = Some(v.trim().to_ascii_lowercase());
                        }
                    } else if let Some(v) = line.strip_prefix("Exec=") {
                        if exec_bin.is_none() {
                            let first = v
                                .split_whitespace()
                                .next()
                                .unwrap_or("")
                                .trim_matches('"');
                            let base = Path::new(first)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            if !base.is_empty() && base != "env" && base != "sh" && base != "bash"
                            {
                                exec_bin = Some(base);
                            }
                        }
                    }
                }
                if let Some(ref pn) = pretty_name {
                    if !stem.is_empty() {
                        desktop_name_map.entry(stem.clone()).or_insert_with(|| pn.clone());
                        if let Some(last_seg) = stem.rsplit('.').next() {
                            desktop_name_map
                                .entry(last_seg.to_string())
                                .or_insert_with(|| pn.clone());
                        }
                    }
                    if let Some(ref wm) = wm_class {
                        desktop_name_map.entry(wm.clone()).or_insert_with(|| pn.clone());
                    }
                }
                if let Some(ic) = icon {
                    if !stem.is_empty() {
                        desktop_icon_map.entry(stem.clone()).or_insert_with(|| ic.clone());
                        if let Some(last_seg) = stem.rsplit('.').next() {
                            desktop_icon_map
                                .entry(last_seg.to_string())
                                .or_insert_with(|| ic.clone());
                        }
                    }
                    if let Some(wm) = wm_class {
                        desktop_icon_map.entry(wm).or_insert_with(|| ic.clone());
                    }
                    if let Some(nm) = name {
                        desktop_icon_map.entry(nm).or_insert_with(|| ic.clone());
                    }
                    if let Some(ex) = exec_bin {
                        desktop_icon_map.entry(ex).or_insert(ic);
                    }
                }
            }
        }

        Self {
            desktop_icon_map,
            desktop_name_map,
            resolved: HashMap::new(),
            font,
        }
    }

    pub fn pretty_app_name(&self, app_id: &str) -> Option<&str> {
        let low = app_id.trim().to_ascii_lowercase();
        if let Some(n) = self.desktop_name_map.get(&low) {
            return Some(n.as_str());
        }
        if let Some(tail) = low.rsplit('.').next() {
            if let Some(n) = self.desktop_name_map.get(tail) {
                return Some(n.as_str());
            }
        }
        None
    }

    pub fn get_icon(&mut self, app_id: &str, title: &str, size: u32) -> RgbaThumb {
        let key = format!("{}:{}@{}", app_id.to_ascii_lowercase(), title.chars().next().unwrap_or('?'), size);
        if let Some(hit) = self.resolved.get(&key) {
            return hit.clone();
        }
        let icon_thumb = self
            .try_load_system_icon(app_id, size)
            .unwrap_or_else(|| self.make_monogram_badge(app_id, title, size));
        self.resolved.insert(key, icon_thumb.clone());
        icon_thumb
    }

    fn try_load_system_icon(&self, app_id: &str, size: u32) -> Option<RgbaThumb> {
        let norm = app_id.trim().to_ascii_lowercase();
        let mut candidates = Vec::new();
        if !norm.is_empty() {
            if let Some(mapped) = self.desktop_icon_map.get(&norm) {
                candidates.push(mapped.clone());
            }
            if let Some(tail) = norm.rsplit('.').next() {
                if let Some(mapped) = self.desktop_icon_map.get(tail) {
                    candidates.push(mapped.clone());
                }
                candidates.push(tail.to_string());
            }
            candidates.push(norm.clone());
        }

        let mut search_paths: Vec<PathBuf> = Vec::new();
        let themes = ["Cosmic", "Pop", "hicolor", "Adwaita"];
        let sizes = ["64x64", "48x48", "128x128", "256x256", "32x32"];
        if let Ok(home) = std::env::var("HOME") {
            let h = PathBuf::from(home);
            for sz in sizes {
                search_paths.push(h.join(format!(".local/share/icons/hicolor/{sz}/apps")));
            }
            search_paths.push(h.join(".local/share/icons"));
        }
        for th in themes {
            for sz in sizes {
                search_paths.push(PathBuf::from(format!("/usr/share/icons/{th}/{sz}/apps")));
            }
        }
        search_paths.push(PathBuf::from("/usr/share/pixmaps"));

        for cand in candidates {
            let cp = Path::new(&cand);
            if cp.is_absolute() && cp.is_file() {
                if let Some(img) = load_png_resized(cp, size) {
                    return Some(img);
                }
            }
            for dir in &search_paths {
                for ext in ["png", "ico", "jpg"] {
                    let p = dir.join(format!("{cand}.{ext}"));
                    if p.is_file() {
                        if let Some(img) = load_png_resized(&p, size) {
                            return Some(img);
                        }
                    }
                }
            }
        }
        None
    }

    fn make_monogram_badge(&self, app_id: &str, title: &str, size: u32) -> RgbaThumb {
        let seed_str = if !app_id.is_empty() { app_id } else { title };
        let mut hash: u32 = 2166136261;
        for b in seed_str.bytes() {
            hash ^= b as u32;
            hash = hash.wrapping_mul(16777619);
        }
        let palette: [(u8, u8, u8); 6] = [
            (56, 189, 248),  // cyan
            (99, 102, 241),  // indigo
            (16, 185, 129),  // emerald
            (245, 158, 11),  // amber
            (236, 72, 153),  // pink
            (139, 92, 246),  // violet
        ];
        let (cr, cg, cb) = palette[(hash as usize) % palette.len()];

        let mut rgba = vec![0u8; (size * size * 4) as usize];
        let rad = (size as f32) * 0.26;
        let half = (size as f32) * 0.5;
        for y in 0..size {
            for x in 0..size {
                let px = x as f32 + 0.5 - half;
                let py = y as f32 + 0.5 - half;
                let bx = half - rad - 0.5;
                let dx = px.abs() - bx;
                let dy = py.abs() - bx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.min(0.0).max(dy.min(0.0)) - rad;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let grad = 1.0 - 0.22 * (y as f32 / size.max(1) as f32);
                    let idx = ((y * size + x) * 4) as usize;
                    rgba[idx] = ((cr as f32) * grad).clamp(0.0, 255.0) as u8;
                    rgba[idx + 1] = ((cg as f32) * grad).clamp(0.0, 255.0) as u8;
                    rgba[idx + 2] = ((cb as f32) * grad).clamp(0.0, 255.0) as u8;
                    rgba[idx + 3] = (cov * 255.0).round() as u8;
                }
            }
        }

        let ch = seed_str
            .rsplit('.')
            .next()
            .unwrap_or(seed_str)
            .chars()
            .find(|c| c.is_alphanumeric())
            .unwrap_or('W')
            .to_ascii_uppercase();

        if let Some(ref font) = self.font {
            let scale = PxScale::from((size as f32) * 0.62);
            let sf = font.as_scaled(scale);
            let gid = sf.glyph_id(ch);
            let adv = sf.h_advance(gid);
            let ascent = sf.ascent();
            let descent = sf.descent();
            let gx = ((size as f32) - adv) * 0.5;
            let gy = ((size as f32) + ascent + descent) * 0.5;
            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(gx, gy));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bb = outlined.px_bounds();
                outlined.draw(|ox, oy, c| {
                    let px = bb.min.x as i32 + ox as i32;
                    let py = bb.min.y as i32 + oy as i32;
                    if px >= 0 && py >= 0 && (px as u32) < size && (py as u32) < size {
                        let idx = (((py as u32) * size + (px as u32)) * 4) as usize;
                        let a = c.clamp(0.0, 1.0);
                        rgba[idx] = ((rgba[idx] as f32) * (1.0 - a) + 255.0 * a) as u8;
                        rgba[idx + 1] = ((rgba[idx + 1] as f32) * (1.0 - a) + 255.0 * a) as u8;
                        rgba[idx + 2] = ((rgba[idx + 2] as f32) * (1.0 - a) + 255.0 * a) as u8;
                    }
                });
            }
        }

        RgbaThumb {
            w: size,
            h: size,
            rgba,
        }
    }
}

fn load_png_resized(path: &Path, size: u32) -> Option<RgbaThumb> {
    let img = image::open(path).ok()?.to_rgba8();
    if img.width() == 0 || img.height() == 0 {
        return None;
    }
    let resized: RgbaImage = if img.width() == size && img.height() == size {
        img
    } else {
        image::imageops::resize(&img, size, size, FilterType::Lanczos3)
    };
    Some(RgbaThumb {
        w: size,
        h: size,
        rgba: resized.into_raw(),
    })
}

pub fn scale_window_capture_to_thumb(src_rgba: &[u8], sw: u32, sh: u32, max_w: u32, max_h: u32) -> Option<RgbaThumb> {
    if sw == 0 || sh == 0 || src_rgba.len() < (sw as usize) * (sh as usize) * 4 {
        return None;
    }
    let img = RgbaImage::from_raw(sw, sh, src_rgba.to_vec())?;
    let ratio = (max_w as f32 / sw as f32).min(max_h as f32 / sh as f32);
    let tw = ((sw as f32 * ratio).round() as u32).clamp(1, max_w);
    let th = ((sh as f32 * ratio).round() as u32).clamp(1, max_h);
    let resized = image::imageops::resize(&img, tw, th, FilterType::Triangle);
    Some(RgbaThumb {
        w: tw,
        h: th,
        rgba: resized.into_raw(),
    })
}
