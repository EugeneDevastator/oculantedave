pub const THUMB_SIZE: [u32; 2] = [120, 90];
pub const THUMB_CAPTION_HEIGHT: u32 = 24;
/// Number of thumbnails decoded at the same time. Deliberately small: decoding
/// a handful of full-size images in parallel is what makes the whole system
/// stutter while a folder is scrolled for the first time.
pub const MAX_THREADS: usize = 2;

use std::{
    collections::{HashMap, HashSet},
    fs::create_dir_all,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{anyhow, bail, Context, Result};
use image::{imageops, DynamicImage, GenericImageView};
use log::{debug, error, trace, warn};

use crate::image_loader::open_image;

/// How often a thumbnail that is being generated is looked for on disk. Doing
/// this on every frame would mean file system calls per thumbnail per frame.
const PENDING_CHECK_INTERVAL: Duration = Duration::from_millis(150);
/// How often an existing thumbnail is checked against its source file so that
/// changed images are picked up while the browser stays open.
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone)]
pub struct Thumbnails {
    inner: Arc<Mutex<ThumbnailCache>>,
}

#[derive(Debug, Default)]
struct ThumbnailCache {
    /// Cache directory, looked up and created only once.
    cache_dir: Option<PathBuf>,
    /// What is known about a source image, keyed by its path.
    entries: HashMap<PathBuf, Entry>,
}

#[derive(Debug)]
enum Entry {
    Pending {
        dest: PathBuf,
        checked: Instant,
    },
    Ready {
        dest: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        checked: Instant,
    },
    Failed,
}

enum Lookup {
    Completed(PathBuf, u64, Option<SystemTime>),
    Pending,
    Failed,
    Regenerate,
}

impl Thumbnails {
    pub fn get<P: AsRef<Path>>(&mut self, path: P) -> Result<PathBuf> {
        let path = path.as_ref();
        trace!("Thumbnail requested for {}", path.display());

        let mut cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cache_dir = match &cache.cache_dir {
            Some(dir) => dir.clone(),
            None => {
                let dir = get_disk_cache_path()?;
                if !dir.exists() {
                    warn!("Thumbnail cache dir missing, creating it");
                    create_dir_all(&dir)?;
                }
                cache.cache_dir = Some(dir.clone());
                dir
            }
        };

        // The common case: the thumbnail is known and used before. This does
        // no file system access at all unless it is time to revalidate.
        let lookup = match cache.entries.get_mut(path) {
            Some(Entry::Ready {
                dest,
                size,
                modified,
                checked,
            }) => {
                if checked.elapsed() < REVALIDATE_INTERVAL {
                    return Ok(dest.clone());
                }
                match std::fs::metadata(path) {
                    Ok(meta) if meta.len() == *size && meta.modified().ok() == *modified => {
                        *checked = Instant::now();
                        return Ok(dest.clone());
                    }
                    _ => Lookup::Regenerate,
                }
            }
            Some(Entry::Pending { dest, checked }) => {
                if checked.elapsed() >= PENDING_CHECK_INTERVAL {
                    *checked = Instant::now();
                    if dest.exists() {
                        let dest = dest.clone();
                        let meta = std::fs::metadata(path).ok();
                        Lookup::Completed(
                            dest,
                            meta.as_ref().map(|m| m.len()).unwrap_or_default(),
                            meta.and_then(|m| m.modified().ok()),
                        )
                    } else if is_scheduled(path) {
                        Lookup::Pending
                    } else {
                        // The worker is done but there is no thumbnail: the
                        // file could not be decoded.
                        Lookup::Failed
                    }
                } else {
                    Lookup::Pending
                }
            }
            Some(Entry::Failed) => Lookup::Failed,
            None => Lookup::Regenerate,
        };

        match lookup {
            Lookup::Completed(dest, size, modified) => {
                cache.entries.insert(
                    path.to_path_buf(),
                    Entry::Ready {
                        dest: dest.clone(),
                        size,
                        modified,
                        checked: Instant::now(),
                    },
                );
                return Ok(dest);
            }
            Lookup::Pending => bail!("Thumbnail is still processing."),
            Lookup::Failed => bail!("Thumbnail generation failed in the past."),
            Lookup::Regenerate => {}
        }

        let meta = std::fs::metadata(path).context("Can't read image metadata")?;
        let size = meta.len();
        let modified = meta.modified().ok();
        let dest = cache_dir.join(path_to_id_with_size(path, size));

        if dest.exists() {
            cache.entries.insert(
                path.to_path_buf(),
                Entry::Ready {
                    dest: dest.clone(),
                    size,
                    modified,
                    checked: Instant::now(),
                },
            );
            return Ok(dest);
        }

        if enqueue(Job {
            source: path.to_path_buf(),
            dest: dest.clone(),
        })
        .is_err()
        {
            cache.entries.insert(path.to_path_buf(), Entry::Failed);
            bail!("Could not enqueue thumbnail generation.");
        }

        cache.entries.insert(
            path.to_path_buf(),
            Entry::Pending {
                dest,
                checked: Instant::now(),
            },
        );
        bail!("Thumbnail not yet present.")
    }
}

/// Reads the size of an image without opening it, then builds the cache id.
pub fn path_to_id<P: AsRef<Path>>(path: P) -> PathBuf {
    let size = std::fs::metadata(path.as_ref())
        .map(|m| m.len())
        .unwrap_or_default();
    path_to_id_with_size(path.as_ref(), size)
}

fn path_to_id_with_size(path: &Path, size: u64) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    PathBuf::from(format!("{}_{size}", hasher.finish())).with_extension("png")
}

pub fn get_disk_cache_path() -> Result<PathBuf> {
    Ok(dirs::cache_dir()
        .ok_or(anyhow!("Can't get cache dir"))?
        .join("oculante")
        .join("thumbnails"))
}

pub fn get_cached_path<P: AsRef<Path>>(path: P) -> PathBuf {
    get_disk_cache_path()
        .unwrap_or_default()
        .join(path_to_id(path))
}

/// Generate a thumbnail synchronously. Used after saving an image so that the
/// new file has a thumbnail right away.
pub fn generate<P: AsRef<Path>>(source_path: P) -> Result<()> {
    let dest_path = get_cached_path(&source_path);
    generate_to(source_path.as_ref(), &dest_path)
}

fn generate_to(source_path: &Path, dest_path: &Path) -> Result<()> {
    debug!(
        "\tGen thumbnail for {} to {}",
        source_path.display(),
        dest_path.display()
    );

    #[cfg(feature = "turbo")]
    let fast = decode_jpeg_thumbnail(source_path);
    #[cfg(not(feature = "turbo"))]
    let fast = None;

    let image = match fast {
        Some(image) => Arc::new(image),
        None => {
            let frame = open_image(source_path, None, None)?;
            frame
                .recv()?
                .get_image_shared()
                .context("Can't get buffer")?
        }
    };

    debug!("\tOpened {}", source_path.display());

    if let Some(parent) = dest_path.parent() {
        create_dir_all(parent)?;
    }

    // Write to a unique temporary file and rename it into place. A half
    // written thumbnail would otherwise be picked up by the UI and fail to
    // decode.
    let temp_path = temp_path(dest_path);
    if let Err(e) = from_existing(&temp_path, image.as_ref()) {
        _ = std::fs::remove_file(&temp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&temp_path, dest_path) {
        _ = std::fs::remove_file(&temp_path);
        return Err(e.into());
    }
    Ok(())
}

/// Decode a JPEG at a reduced scale for the thumbnail. TurboJPEG can scale in
/// the DCT domain, which is much cheaper than decoding a full size photo and
/// then throwing almost all of it away.
#[cfg(feature = "turbo")]
fn decode_jpeg_thumbnail(source_path: &Path) -> Option<DynamicImage> {
    let is_jpeg = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg"))
        .unwrap_or(false);
    if !is_jpeg {
        return None;
    }

    let jpeg_data = std::fs::read(source_path).ok()?;
    let mut decompressor = turbojpeg::Decompressor::new().ok()?;
    let header = decompressor.read_header(&jpeg_data).ok()?;
    if header.is_lossless {
        return None;
    }

    // Pick the smallest scale that still has enough pixels for the thumbnail.
    let mut best: Option<(turbojpeg::ScalingFactor, usize, usize)> = None;
    for factor in turbojpeg::Decompressor::supported_scaling_factors() {
        let scaled = header.scaled(factor);
        if scaled.width >= THUMB_SIZE[0] as usize && scaled.height >= THUMB_SIZE[1] as usize {
            let area = scaled.width * scaled.height;
            if best
                .map(|(_, width, height)| area < width * height)
                .unwrap_or(true)
            {
                best = Some((factor, scaled.width, scaled.height));
            }
        }
    }

    let (factor, width, height) = best?;
    decompressor.set_scaling_factor(factor).ok()?;
    let mut image = turbojpeg::Image {
        pixels: vec![0; 3 * width * height],
        width,
        pitch: 3 * width,
        height,
        format: turbojpeg::PixelFormat::RGB,
    };
    decompressor
        .decompress(&jpeg_data, image.as_deref_mut())
        .ok()?;
    let rgb = image::RgbImage::from_raw(width as u32, height as u32, image.pixels)?;
    Some(DynamicImage::ImageRgb8(rgb))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(dest: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = dest.as_os_str().to_owned();
    // Keep a recognizable image extension, `save` picks the encoder from it.
    name.push(format!(".{}.{counter}.tmp.png", std::process::id()));
    PathBuf::from(name)
}

struct Job {
    source: PathBuf,
    dest: PathBuf,
}

static JOB_QUEUE: OnceLock<Sender<Job>> = OnceLock::new();
static SCHEDULED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn is_scheduled(path: &Path) -> bool {
    SCHEDULED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(path)
}

/// Queue a thumbnail for generation. A small, fixed number of workers consume
/// the queue, which keeps decoding from taking over the machine.
fn enqueue(job: Job) -> Result<()> {
    let mut scheduled = SCHEDULED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !scheduled.insert(job.source.clone()) {
        // Another thumbnail instance already asked for this one.
        return Ok(());
    }
    job_queue()
        .send(job)
        .map_err(|e| anyhow!("Thumbnail queue unavailable: {e}"))
}

fn job_queue() -> &'static Sender<Job> {
    JOB_QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));
        let workers = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, MAX_THREADS))
            .unwrap_or(1);
        for _ in 0..workers {
            let receiver = receiver.clone();
            thread::spawn(move || loop {
                let job = {
                    let receiver = receiver.lock().unwrap_or_else(|e| e.into_inner());
                    receiver.recv()
                };
                let Ok(job) = job else {
                    return;
                };
                if let Err(e) = generate_to(&job.source, &job.dest) {
                    error!(
                        "Error generating thumbnail for {}: {e}",
                        job.source.display()
                    );
                }
                SCHEDULED
                    .get_or_init(Default::default)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.source);
            });
        }
        sender
    })
}

pub fn from_existing<P: AsRef<Path>>(dest_path: P, image: &DynamicImage) -> Result<()> {
    debug!("TMB=> Original image size: {:?}", image.dimensions());

    let target_width = 120;
    let target_height = 90;
    let desired_aspect = target_width as f32 / target_height as f32;

    let (orig_width, orig_height) = image.dimensions();
    let orig_aspect = orig_width as f32 / orig_height as f32;

    let (crop_width, crop_height) = if orig_aspect > desired_aspect {
        // Image is too wide. Crop horizontally.
        let crop_w = (desired_aspect * orig_height as f32).round() as u32;
        (crop_w, orig_height)
    } else {
        // Image is too tall or just right width. Crop vertically.
        let crop_h = (orig_width as f32 / desired_aspect).round() as u32;
        (orig_width, crop_h)
    };

    let x_offset = (orig_width - crop_width) / 2;
    let y_offset = (orig_height - crop_height) / 2;

    let cropped_img =
        imageops::crop_imm(image, x_offset, y_offset, crop_width, crop_height).to_image();

    let mut d = DynamicImage::ImageRgba8(cropped_img);
    let op = crate::image_editing::ImageOperation::Resize {
        dimensions: (target_width, target_height),
        aspect: false,
        filter: crate::image_editing::ScaleFilter::Bilinear,
    };
    op.process_image(&mut d)?;
    d.save(&dest_path)?;

    Ok(())
}

#[test]
fn test_thumbs() {
    std::env::set_var("RUST_LOG", "debug");
    let _ = env_logger::try_init();
    let mut thumbs = Thumbnails::default();
    _ = thumbs.get("tests/rust.png");
    _ = thumbs.get("tests/ultrahigh.png");
    _ = thumbs.get("tests/mohsen-karimi.webp");
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[cfg(feature = "turbo")]
#[test]
fn jpeg_thumbnail_is_decoded_at_a_reduced_scale() {
    let path = Path::new("tests/large_image.jpg");
    let Some(full_size) = image::image_dimensions(path).ok() else {
        return;
    };
    let thumb_source = decode_jpeg_thumbnail(path).expect("JPEG should decode");
    let (width, height) = thumb_source.dimensions();
    assert!(width >= THUMB_SIZE[0]);
    assert!(height >= THUMB_SIZE[1]);
    assert!(
        width < full_size.0,
        "thumbnail source should be smaller than the original image"
    );
}
