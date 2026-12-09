use std::{
    fs::File,
    io::{Cursor, Read},
    path::Path,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::{App, AppContext as _, Asset, RenderImage, SharedString};
use image::{Frame, ImageFormat, ImageReader, Limits};

use crate::host::HostOs;
use crate::{app::CatalogIcon, i18n::t};

pub(crate) const PRESETS: &[(&str, CatalogIcon)] = &[
    ("server", CatalogIcon::Server),
    ("board", CatalogIcon::CircuitBoard),
    ("laptop", CatalogIcon::Laptop),
    ("network", CatalogIcon::Network),
    ("containers", CatalogIcon::Boxes),
    ("radio", CatalogIcon::RadioTower),
    ("desktop", CatalogIcon::Monitor),
    ("phone", CatalogIcon::Smartphone),
    ("tablet", CatalogIcon::Tablet),
    ("cpu", CatalogIcon::Cpu),
    ("gpu", CatalogIcon::Gpu),
    ("drive", CatalogIcon::HardDrive),
    ("storage", CatalogIcon::ServerCog),
    ("router", CatalogIcon::Router),
    ("wifi", CatalogIcon::Wifi),
    ("cloud", CatalogIcon::Cloud),
    ("database", CatalogIcon::Database),
    ("terminal", CatalogIcon::SquareTerminal),
    ("code", CatalogIcon::CodeXml),
    ("security", CatalogIcon::ShieldCheck),
    ("kubernetes", CatalogIcon::ShipWheel),
    ("home", CatalogIcon::House),
    ("tools", CatalogIcon::Wrench),
    ("bookmark", CatalogIcon::Bookmark),
];

pub(crate) fn system(value: &str) -> Option<HostOs> {
    HostOs::from_stored(value.strip_prefix("os:")?)
}

pub(crate) fn label(value: Option<&str>) -> SharedString {
    match value {
        Some("server") => t!("host.icon.server"),
        Some("board") => t!("host.icon.board"),
        Some("laptop") => t!("host.icon.laptop"),
        Some("network") => t!("host.icon.network"),
        Some("containers") => t!("host.icon.containers"),
        Some("radio") => t!("host.icon.radio"),
        Some("desktop") => t!("host.icon.desktop"),
        Some("phone") => t!("host.icon.phone"),
        Some("tablet") => t!("host.icon.tablet"),
        Some("cpu") => t!("host.icon.cpu"),
        Some("gpu") => t!("host.icon.gpu"),
        Some("drive") => t!("host.icon.drive"),
        Some("storage") => t!("host.icon.storage"),
        Some("router") => t!("host.icon.router"),
        Some("wifi") => t!("host.icon.wifi"),
        Some("cloud") => t!("host.icon.cloud"),
        Some("database") => t!("host.icon.database"),
        Some("terminal") => t!("host.icon.terminal"),
        Some("code") => t!("host.icon.code"),
        Some("security") => t!("host.icon.security"),
        Some("kubernetes") => t!("host.icon.kubernetes"),
        Some("home") => t!("host.icon.home"),
        Some("tools") => t!("host.icon.tools"),
        Some("bookmark") => t!("host.icon.bookmark"),
        Some(value) if value.starts_with(PNG_PREFIX) => t!("host.icon.custom"),
        Some(value) => system(value)
            .map(|system| system.label().into())
            .unwrap_or_else(|| t!("host.icon.auto")),
        _ => t!("host.icon.auto"),
    }
}

pub(crate) const PNG_PREFIX: &str = "png:";
const ICON_SIZE: u32 = 64;

fn limits(side: u32) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(side);
    limits.max_image_height = Some(side);
    limits.max_alloc = Some(u64::from(side).pow(2) * 16);
    limits
}

pub(crate) fn import(path: &Path) -> anyhow::Result<SharedString> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut input = Vec::new();
    File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut input)?;
    anyhow::ensure!(input.len() as u64 <= MAX_BYTES);
    let format = image::guess_format(&input)?;
    anyhow::ensure!(matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ));
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    reader.limits(limits(4096));
    let thumbnail = reader
        .decode()?
        .thumbnail(ICON_SIZE, ICON_SIZE)
        .into_rgba8();
    let mut png = Cursor::new(Vec::new());
    thumbnail.write_to(&mut png, ImageFormat::Png)?;
    Ok(format!("{PNG_PREFIX}{}", STANDARD.encode(png.into_inner())).into())
}

/// The asset cache shares the decoded thumbnail across rows and tabs.
pub(crate) struct Thumbnail;

impl Asset for Thumbnail {
    type Source = SharedString;
    type Output = Option<Arc<RenderImage>>;

    fn load(
        source: SharedString,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        cx.background_spawn(async move {
            let encoded = source.strip_prefix(PNG_PREFIX)?;
            if encoded.len() > 32 * 1024 {
                return None;
            }
            let bytes = STANDARD.decode(encoded).ok()?;
            let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
            reader.limits(limits(ICON_SIZE));
            let mut pixels = reader.decode().ok()?.into_rgba8();
            for pixel in pixels.pixels_mut() {
                pixel.0.swap(0, 2); // GPUI renders BGRA.
            }
            Some(Arc::new(RenderImage::new([Frame::new(pixels)])))
        })
    }
}
