use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use image::{DynamicImage, GenericImageView, Rgb32FImage};
use rawler::decoders::{Camera, RawDecodeParams};
use rawler::dng::writer::DngWriter;
use rawler::dng::{
    CompressionParams, CropMode, DNG_VERSION_V1_4, DngCompression, DngPhotometricConversion,
};
use rawler::formats::tiff::{IFD, SRational};
use rawler::imgop::xyz::Illuminant;
use rawler::rawimage::{RawImage, RawImageData, RawPhotometricInterpretation, WhiteLevel};
use rawler::rawsource::RawSource;
use rawler::tags::DngTag;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::app::settings::AppSettings;
use crate::decode::as_shot::{AsShot, as_shot_from_bytes};
use crate::decode::image_loader::{is_embedded_preview, load_base_image_from_bytes};
use crate::merge::align::warp_with;
use crate::merge::dng::xyz_to_working;
use crate::merge::raster::{Interpolation, Raster};
use crate::metadata::exif_processing::read_exif_data_from_bytes;
use crate::render::image_processing::downscale_f32_image_if_needed;

const MAGIC: &[u8] = b"RapidRAW Photo Proxy\0";
const EXTENSION: &str = ".photo-proxy";
pub const VERSION: &str = "1";
const EDGE: u32 = 2560;
const JPEG_QUALITY: u8 = 94;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub is_embedded_preview: bool,
    pub as_shot: AsShot,
    pub exif: HashMap<String, String>,
    peak: f32,
}

pub fn of(source: &Path) -> Option<PathBuf> {
    let proxy = beside(source)?;
    (!source.exists() && proxy.exists()).then_some(proxy)
}

pub fn beside(source: &Path) -> Option<PathBuf> {
    let name = source.file_name()?.to_str()?;
    Some(source.with_file_name(format!(".{name}{EXTENSION}")))
}

pub fn source_name(proxy: &Path) -> Option<&str> {
    proxy
        .file_name()?
        .to_str()?
        .strip_prefix('.')?
        .strip_suffix(EXTENSION)
}

pub fn is_proxy_file(path: &Path) -> bool {
    path.to_str().is_some_and(|path| path.ends_with(EXTENSION))
}

pub fn is_photo_proxy(bytes: &[u8]) -> bool {
    header(bytes).is_some()
}

pub fn header(bytes: &[u8]) -> Option<Header> {
    let root = IFD::new_root(&mut Cursor::new(bytes), 0).ok()?;
    let private = root
        .get_entry(DngTag::DNGPrivateData)?
        .value
        .get_data()
        .ok()?;
    serde_json::from_slice(private.strip_prefix(MAGIC)?).ok()
}

pub fn create(bytes: &[u8], path: &str, settings: &AppSettings) -> Result<Vec<u8>> {
    let image = load_base_image_from_bytes(bytes, path, false, settings, None)?;
    let (width, height) = image.dimensions();
    let mut small = downscale_f32_image_if_needed(&image, EDGE, EDGE)
        .unwrap_or(image)
        .into_rgb32f();
    let peak = small.par_iter().copied().reduce(|| 1.0, f32::max);
    small.par_iter_mut().for_each(|v| *v /= peak);
    let header = Header {
        width,
        height,
        is_embedded_preview: is_embedded_preview(path),
        as_shot: as_shot_from_bytes(path, bytes),
        exif: read_exif_data_from_bytes(path, bytes),
        peak,
    };
    encode_dng(small, &header)
}

fn encode_dng(image: Rgb32FImage, header: &Header) -> Result<Vec<u8>> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let color_matrix = xyz_to_working().into_iter().map(|v| v as f32).collect();
    let mut raw = RawImage::new_with_data(
        Camera {
            clean_make: "RapidRAW".into(),
            clean_model: "Photo Proxy".into(),
            color_matrix: HashMap::from([(Illuminant::D65, color_matrix)]),
            ..Default::default()
        },
        RawImageData::Float(image.into_raw()),
        width * 3,
        height,
        3,
        [1.0; 4],
        RawPhotometricInterpretation::LinearRaw,
        None,
        Some(WhiteLevel(vec![1; 3])),
        false,
    );
    raw.baseline_exposure = Some(SRational::new(
        (header.peak.log2() * 100_000.0).round() as i32,
        100_000,
    ));

    let mut out = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut out, DNG_VERSION_V1_4)?;
    let mut frame = dng.subframe_on_root(0);
    frame.raw_image(
        &raw,
        CropMode::None,
        DngCompression::Lossy,
        DngPhotometricConversion::Original,
        &CompressionParams {
            lossy_jpeg_quality: JPEG_QUALITY,
            ..Default::default()
        },
    )?;
    frame.finalize()?;
    dng.load_base_tags(&raw)?;
    let private = [MAGIC, &serde_json::to_vec(header)?].concat();
    dng.root_ifd_mut()
        .add_tag(DngTag::DNGPrivateData, private.as_slice());
    dng.close()?;
    Ok(out.into_inner())
}

pub fn decode(bytes: &[u8], full_size: bool) -> Result<(DynamicImage, Header)> {
    let invalid = || anyhow!("The photo proxy is damaged");
    let header = header(bytes).ok_or_else(invalid)?;
    let source = RawSource::new_from_slice(bytes);
    let mut raw =
        rawler::get_decoder(&source)?.raw_image(&source, &RawDecodeParams::default(), false)?;
    raw.apply_scaling()?;
    let RawImageData::Float(mut pixels) = raw.data else {
        return Err(invalid());
    };
    pixels.par_iter_mut().for_each(|v| *v *= header.peak);
    let mut image =
        Rgb32FImage::from_raw(raw.width as u32, raw.height as u32, pixels).ok_or_else(invalid)?;
    if full_size {
        image = enlarge(image, header.width, header.height);
    }
    Ok((DynamicImage::ImageRgb32F(image), header))
}

fn enlarge(image: Rgb32FImage, width: u32, height: u32) -> Rgb32FImage {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let source = Raster::from_data(w, h, 3, image.into_raw());
    let (scale_x, scale_y) = (w as f64 / width as f64, h as f64 / height as f64);
    let (mut out, _) = warp_with(
        &source,
        width as usize,
        height as usize,
        Interpolation::Bicubic,
        |x, y| Some(((x + 0.5) * scale_x - 0.5, (y + 0.5) * scale_y - 0.5)),
    );
    out.data.par_iter_mut().for_each(|v| *v = v.max(0.0));
    Rgb32FImage::from_raw(width, height, out.data).expect("the buffer matches the size")
}
