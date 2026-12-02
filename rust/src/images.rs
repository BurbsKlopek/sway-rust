use crate::bridge;
use crate::catalog::{get_safe_public_https, is_safe_public_https_url, shared_http_agent};
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use image::imageops::FilterType;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_GPU_TEXTURES: usize = 90;
const MAX_UPLOAD_PER_FRAME: usize = 2;
const MAX_PENDING_JOBS: usize = 24;
const MAX_FAILED_CACHE: usize = 256;
const FAILED_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_DISK_CACHE_FILES: usize = 128;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 4096;
const MAX_IMAGE_PIXELS: u64 = 12_000_000;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImgKind {
    Poster,
    BackdropBlurred,
    BackdropCrisp,
}

impl ImgKind {
    #[inline]
    const fn idx(self) -> usize {
        match self {
            ImgKind::Poster => 0,
            ImgKind::BackdropBlurred => 1,
            ImgKind::BackdropCrisp => 2,
        }
    }
}

struct CachedTex {
    handle: TextureHandle,
    last_used: u64,
}

struct FetchJob {
    url: String,
    kind: ImgKind,
    ctx: Context,
}

struct DecodeResult {
    url: String,
    kind: ImgKind,
    img: Option<ColorImage>,
}

#[derive(Default)]
struct WorkQueue {
    jobs: VecDeque<FetchJob>,
    closed: bool,
}

pub struct ImageCache {
    textures: [HashMap<String, CachedTex>; 3],
    in_flight: [HashSet<String>; 3],
    failed: [HashMap<String, Instant>; 3],
    access_tick: u64,
    queue: Arc<(Mutex<WorkQueue>, Condvar)>,
    res_rx: Receiver<DecodeResult>,
}

impl ImageCache {
    pub fn new() -> Self {
        let queue = Arc::new((Mutex::new(WorkQueue::default()), Condvar::new()));
        let (res_tx, res_rx) = mpsc::channel::<DecodeResult>();
        let disk_cache_dir = PathBuf::from(bridge::get_cache_dir()).join("img_cache");
        let _ = fs::create_dir_all(&disk_cache_dir);
        let disk_dir = Arc::new(disk_cache_dir);

        // Spawn 4 lightweight worker threads sharing a priority bounded work queue
        for worker_idx in 0..4 {
            let q = Arc::clone(&queue);
            let tx_c = res_tx.clone();
            let dir_c = Arc::clone(&disk_dir);
            let _ = std::thread::Builder::new()
                .name(format!("sway-img-{worker_idx}"))
                .spawn(move || {
                    let agent = shared_http_agent();
                    loop {
                        let job = {
                            let (lock, cvar) = &*q;
                            let Ok(mut guard) = lock.lock() else { break };
                            while guard.jobs.is_empty() && !guard.closed {
                                match cvar.wait(guard) {
                                    Ok(g) => guard = g,
                                    Err(_) => return,
                                }
                            }
                            if guard.closed && guard.jobs.is_empty() {
                                break;
                            }
                            guard.jobs.pop_front()
                        };
                        let Some(FetchJob { url, kind, ctx }) = job else {
                            continue;
                        };
                        let decoded = fetch_and_decode(agent, &dir_c, &url, kind);
                        let _ = tx_c.send(DecodeResult {
                            url,
                            kind,
                            img: decoded,
                        });
                        ctx.request_repaint();
                    }
                });
        }

        Self {
            textures: [HashMap::new(), HashMap::new(), HashMap::new()],
            in_flight: [HashSet::new(), HashSet::new(), HashSet::new()],
            failed: [HashMap::new(), HashMap::new(), HashMap::new()],
            access_tick: 0,
            queue,
            res_rx,
        }
    }

    pub fn poll(&mut self, ctx: &Context) {
        let mut uploaded = 0usize;
        while uploaded < MAX_UPLOAD_PER_FRAME {
            let Ok(res) = self.res_rx.try_recv() else {
                break;
            };
            let k = res.kind.idx();
            self.in_flight[k].remove(&res.url);

            let Some(img) = res.img else {
                let failed_map = &mut self.failed[k];
                if failed_map.len() >= MAX_FAILED_CACHE {
                    let now = Instant::now();
                    failed_map
                        .retain(|_, ts| now.saturating_duration_since(*ts) < FAILED_RETRY_COOLDOWN);
                    if failed_map.len() >= MAX_FAILED_CACHE {
                        failed_map.clear();
                    }
                }
                failed_map.insert(res.url, Instant::now());
                continue;
            };

            self.access_tick = self.access_tick.wrapping_add(1);
            let tex_name = format!("sway_img_{:?}_{}", res.kind, res.url);
            let handle = ctx.load_texture(tex_name, img, TextureOptions::LINEAR);
            self.textures[k].insert(
                res.url,
                CachedTex {
                    handle,
                    last_used: self.access_tick,
                },
            );
            uploaded += 1;
            self.evict_lru_if_needed();
        }

        // If more decoded images are waiting, schedule next frame cleanly without spiking GL uploads.
        if uploaded >= MAX_UPLOAD_PER_FRAME {
            ctx.request_repaint();
        }
    }

    fn total_textures(&self) -> usize {
        self.textures[0].len() + self.textures[1].len() + self.textures[2].len()
    }

    fn evict_lru_if_needed(&mut self) {
        while self.total_textures() > MAX_GPU_TEXTURES {
            let mut oldest: Option<(usize, String, u64)> = None;
            for (bucket_idx, map) in self.textures.iter().enumerate() {
                for (url, entry) in map {
                    if oldest
                        .as_ref()
                        .is_none_or(|(_, _, tick)| entry.last_used < *tick)
                    {
                        oldest = Some((bucket_idx, url.clone(), entry.last_used));
                    }
                }
            }
            if let Some((bucket_idx, url, _)) = oldest {
                self.textures[bucket_idx].remove(&url);
            } else {
                break;
            }
        }
    }

    /// Zero-allocation lookup on cache hit; pushes visible misses to the front of the work queue.
    pub fn get_or_request(
        &mut self,
        url: &str,
        kind: ImgKind,
        ctx: &Context,
    ) -> Option<&TextureHandle> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        let k = kind.idx();
        if let Some(entry) = self.textures[k].get_mut(trimmed) {
            self.access_tick = self.access_tick.wrapping_add(1);
            entry.last_used = self.access_tick;
            return self.textures[k].get(trimmed).map(|e| &e.handle);
        }
        self.enqueue(trimmed, kind, ctx, true);
        None
    }

    /// Low-priority lookahead prefetch (appended to queue back; dropped if queue is saturated).
    pub fn prefetch(&mut self, url: &str, kind: ImgKind, ctx: &Context) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return;
        }
        let k = kind.idx();
        if self.textures[k].contains_key(trimmed) {
            return;
        }
        self.enqueue(trimmed, kind, ctx, false);
    }

    fn enqueue(&mut self, url: &str, kind: ImgKind, ctx: &Context, high_priority: bool) {
        let k = kind.idx();
        if self.in_flight[k].contains(url) {
            return;
        }
        if let Some(&failed_at) = self.failed[k].get(url) {
            if failed_at.elapsed() < FAILED_RETRY_COOLDOWN {
                return;
            }
            self.failed[k].remove(url);
        }

        let (lock, cvar) = &*self.queue;
        let Ok(mut guard) = lock.lock() else { return };
        if !high_priority && guard.jobs.len() >= MAX_PENDING_JOBS {
            return;
        }
        if high_priority && guard.jobs.len() >= MAX_PENDING_JOBS {
            if let Some(dropped) = guard.jobs.pop_back() {
                self.in_flight[dropped.kind.idx()].remove(&dropped.url);
            }
        }
        let owned = url.to_string();
        self.in_flight[k].insert(owned.clone());
        let job = FetchJob {
            url: owned,
            kind,
            ctx: ctx.clone(),
        };
        if high_priority {
            guard.jobs.push_front(job);
        } else {
            guard.jobs.push_back(job);
        }
        cvar.notify_one();
    }
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            guard.jobs.clear();
            cvar.notify_all();
        }
    }
}

pub(crate) fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn disk_cache_path(cache_dir: &Path, url: &str) -> PathBuf {
    cache_dir.join(format!("{:016x}.img", fnv1a_64(url.as_bytes())))
}

fn prune_disk_cache_if_needed(cache_dir: &Path) {
    let Ok(rd) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = rd
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((e.path(), modified))
        })
        .collect();
    if entries.len() <= MAX_DISK_CACHE_FILES {
        return;
    }
    entries.sort_by_key(|(_, ts)| *ts);
    let to_remove = entries.len().saturating_sub(MAX_DISK_CACHE_FILES * 3 / 4);
    for (p, _) in entries.into_iter().take(to_remove) {
        let _ = fs::remove_file(p);
    }
}

fn fetch_image_bytes(_agent: &ureq::Agent, cache_dir: &Path, url: &str) -> Option<Vec<u8>> {
    if !is_safe_public_https_url(url) {
        return None;
    }
    let path = disk_cache_path(cache_dir, url);
    if let Ok(cached) = fs::read(&path) {
        if !cached.is_empty() && cached.len() as u64 <= MAX_IMAGE_BYTES {
            return Some(cached);
        }
    }

    let resp = get_safe_public_https(url, 3).ok()?;
    let cap = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.min(MAX_IMAGE_BYTES as usize))
        .unwrap_or(131_072);
    let mut bytes = Vec::with_capacity(cap);
    resp.into_reader()
        .take(MAX_IMAGE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_IMAGE_BYTES {
        return None;
    }

    // Persist compressed image bytes atomically using a unique temp path
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("img");
    let tmp = cache_dir.join(format!("{stem}.{seq}.tmp"));
    if fs::write(&tmp, &bytes).is_ok() {
        if fs::rename(&tmp, &path).is_ok() {
            prune_disk_cache_if_needed(cache_dir);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
    Some(bytes)
}

pub(crate) fn decode_bounded_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);

    let mut dim_reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    dim_reader.limits(limits.clone());
    let (w, h) = dim_reader.into_dimensions().ok()?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIM
        || h > MAX_IMAGE_DIM
        || (w as u64).saturating_mul(h as u64) > MAX_IMAGE_PIXELS
    {
        return None;
    }

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    reader.decode().ok()
}

fn fetch_and_decode(
    agent: &ureq::Agent,
    cache_dir: &Path,
    url: &str,
    kind: ImgKind,
) -> Option<ColorImage> {
    let bytes = fetch_image_bytes(agent, cache_dir, url)?;
    let dyn_img = decode_bounded_image(&bytes)?;

    match kind {
        ImgKind::Poster => {
            // Crisp 540x810 max poster decode for razor-sharp 4K cards with minimal VRAM
            let scaled = if dyn_img.width() > 540 || dyn_img.height() > 810 {
                dyn_img.resize(540, 810, FilterType::Triangle)
            } else {
                dyn_img
            };
            let rgba = scaled.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
        ImgKind::BackdropCrisp => {
            let scaled = if dyn_img.width() > 960 || dyn_img.height() > 540 {
                dyn_img.resize(960, 540, FilterType::Triangle)
            } else {
                dyn_img
            };
            let rgba = scaled.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
        ImgKind::BackdropBlurred => {
            // Downscale to 320x180 + 2-pass O(W*H) separable box blur -> ultra-creamy cinema aura!
            let small = dyn_img.resize_exact(320, 180, FilterType::Triangle);
            let mut rgba = small.to_rgba8();
            fast_box_blur_rgba(&mut rgba, 9);
            fast_box_blur_rgba(&mut rgba, 7);
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
    }
}

/// O(W * H) sliding-window separable RGBA box blur (radius-independent complexity, L1-cache friendly).
pub(crate) fn fast_box_blur_rgba(img: &mut image::RgbaImage, radius: usize) {
    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 || radius == 0 {
        return;
    }

    let mut tmp = vec![0u8; w * h * 4];
    {
        let src = img.as_raw();
        let init_right = radius.min(w - 1);

        // Horizontal sliding-window pass: O(W * H)
        for y in 0..h {
            let row_off = y * w * 4;
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            for xx in 0..=init_right {
                let idx = row_off + xx * 4;
                sr += src[idx] as u32;
                sg += src[idx + 1] as u32;
                sb += src[idx + 2] as u32;
            }
            let mut cnt = (init_right + 1) as u32;

            for x in 0..w {
                let out_idx = row_off + x * 4;
                tmp[out_idx] = (sr / cnt) as u8;
                tmp[out_idx + 1] = (sg / cnt) as u8;
                tmp[out_idx + 2] = (sb / cnt) as u8;
                tmp[out_idx + 3] = 255;

                let add_x = x + 1 + radius;
                if add_x < w {
                    let idx = row_off + add_x * 4;
                    sr += src[idx] as u32;
                    sg += src[idx + 1] as u32;
                    sb += src[idx + 2] as u32;
                    cnt += 1;
                }
                if x >= radius {
                    let rem_x = x - radius;
                    let idx = row_off + rem_x * 4;
                    sr -= src[idx] as u32;
                    sg -= src[idx + 1] as u32;
                    sb -= src[idx + 2] as u32;
                    cnt -= 1;
                }
            }
        }
    }

    // Vertical sliding-window pass in row-major order (L1 cache resident): O(W * H)
    let dst = img.as_mut();
    let mut col_r = vec![0u32; w];
    let mut col_g = vec![0u32; w];
    let mut col_b = vec![0u32; w];

    let init_bottom = radius.min(h - 1);
    for yy in 0..=init_bottom {
        let row_off = yy * w * 4;
        for x in 0..w {
            let idx = row_off + x * 4;
            col_r[x] += tmp[idx] as u32;
            col_g[x] += tmp[idx + 1] as u32;
            col_b[x] += tmp[idx + 2] as u32;
        }
    }
    let mut cnt = (init_bottom + 1) as u32;

    for y in 0..h {
        let row_off = y * w * 4;
        for x in 0..w {
            let out_idx = row_off + x * 4;
            dst[out_idx] = (col_r[x] / cnt) as u8;
            dst[out_idx + 1] = (col_g[x] / cnt) as u8;
            dst[out_idx + 2] = (col_b[x] / cnt) as u8;
            dst[out_idx + 3] = 255;
        }

        let add_y = y + 1 + radius;
        if add_y < h {
            let add_off = add_y * w * 4;
            for x in 0..w {
                let idx = add_off + x * 4;
                col_r[x] += tmp[idx] as u32;
                col_g[x] += tmp[idx + 1] as u32;
                col_b[x] += tmp[idx + 2] as u32;
            }
            cnt += 1;
        }
        if y >= radius {
            let rem_off = (y - radius) * w * 4;
            for x in 0..w {
                let idx = rem_off + x * 4;
                col_r[x] -= tmp[idx] as u32;
                col_g[x] -= tmp[idx + 1] as u32;
                col_b[x] -= tmp[idx + 2] as u32;
            }
            cnt -= 1;
        }
    }
}
