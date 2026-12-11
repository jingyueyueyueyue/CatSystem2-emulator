use std::{collections::BTreeMap, io::Write};

use cs2_formats::HgFile;
use flate2::{Compression, write::ZlibEncoder};

use super::{AnimationFrameSelection, FrameMetadata, RendererError, Result, RgbaFrame, RgbaFrameSet, alpha_len, rgba_len};

const MAX_HG_FRAMES: usize = 4096;
const MAX_HG_TAGS: usize = 65536;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum HgContainer {
    #[default]
    None,
    Hg2V10,
    Hg2V20,
    Hg2V25,
    Hg3V300,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HgTagKind {
    StandardInfo,
    NativeImage,
    Jpeg,
    Wbp,
    Jpa,
    Alpha,
    ImageSlice,
    Attribute,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HgTagInfo {
    pub name: [u8; 8],
    pub kind: HgTagKind,
    pub offset: usize,
    pub length: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HgFrameInfo {
    pub id: u32,
    pub offset: usize,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    pub image_offset: [i32; 2],
    pub canvas_size: [u32; 2],
    pub alpha_flag: u32,
    pub base: [i32; 2],
    pub tags: Vec<HgTagInfo>,
    pub attributes: BTreeMap<u16, [u32; 5]>,
}

/// Frame-local `atsNNNN` values decoded from an HG container.
///
/// The renderer keeps these values beside the decoded raster rather than
/// folding them into `FrameMetadata`: attributes belong to one HG frame and
/// therefore do not have a meaningful value for a window or multi-frame
/// composition. The decoder remains responsible for interpreting the five
/// DWORDs; this type only preserves their identity and values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HgFrameAttributes {
    values: BTreeMap<u16, [u32; 5]>,
}

impl HgFrameAttributes {
    pub fn new(values: BTreeMap<u16, [u32; 5]>) -> Self {
        Self { values }
    }

    pub fn from_frame_info(frame: &HgFrameInfo) -> Self {
        Self::new(frame.attributes.clone())
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn get(&self, id: u16) -> Option<[u32; 5]> {
        self.values.get(&id).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&u16, &[u32; 5])> {
        self.values.iter()
    }

    pub fn as_map(&self) -> &BTreeMap<u16, [u32; 5]> {
        &self.values
    }

    pub fn into_map(self) -> BTreeMap<u16, [u32; 5]> {
        self.values
    }
}

impl HgFrameInfo {
    pub fn attributes_view(&self) -> HgFrameAttributes {
        HgFrameAttributes::from_frame_info(self)
    }

    pub fn attribute(&self, id: u16) -> Option<[u32; 5]> {
        self.attributes.get(&id).copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HgInspection {
    pub container: HgContainer,
    pub header_size: u32,
    pub version: u32,
    pub frames: Vec<HgFrameInfo>,
}

impl HgInspection {
    /// Inspects the directory produced by parsing these same immutable bytes.
    pub fn from_parsed(data: &[u8], file: &HgFile) -> Result<Self> {
        match &file.signature {
            b"HG-2" => inspect_hg2(file),
            b"HG-3" => inspect_hg3(data, file),
            _ => Err(RendererError::Decode { message: "unsupported HG signature".into() }),
        }
    }

    pub fn has_native_pixels(&self) -> bool {
        self.frames.iter().any(|frame| {
            frame
                .tags
                .iter()
                .any(|tag| matches!(tag.kind, HgTagKind::NativeImage | HgTagKind::ImageSlice))
        })
    }

    pub fn unsupported_tags(&self) -> impl Iterator<Item = &HgTagInfo> {
        self.frames.iter().flat_map(|frame| {
            frame
                .tags
                .iter()
                .filter(|tag| tag.kind == HgTagKind::Jpa)
        })
    }

    pub fn require_native_pixels(&self) -> Result<()> {
        if let Some(frame) = self
            .frames
            .iter()
            .find(|frame| !matches!(frame.bit_depth as u16 as i16, 24 | 32))
        {
            return Err(RendererError::InvalidHgStructure {
                message: format!(
                    "unsupported HG bit depth {} in frame {}",
                    frame.bit_depth, frame.id
                ),
            });
        }
        if let Some(tag) = self
            .frames
            .iter()
            .flat_map(|frame| frame.tags.iter())
            .find(|tag| tag.kind == HgTagKind::Jpa)
        {
            return Err(RendererError::UnsupportedHgEncoding { tag: tag.name });
        }
        if let Some(frame) = self.frames.iter().find(|frame| {
            !frame
                .tags
                .iter()
                .any(|tag| matches!(tag.kind, HgTagKind::NativeImage | HgTagKind::ImageSlice))
        }) {
            return Err(RendererError::InvalidHgStructure {
                message: format!("HG frame {} has no native image payload", frame.id),
            });
        }
        Ok(())
    }

    pub fn require_decodable_pixels(&self) -> Result<()> {
        if let Some(frame) = self
            .frames
            .iter()
            .find(|frame| !matches!(frame.bit_depth as u16 as i16, 24 | 32))
        {
            return Err(RendererError::InvalidHgStructure {
                message: format!(
                    "unsupported HG bit depth {} in frame {}",
                    frame.bit_depth, frame.id
                ),
            });
        }
        if let Some(tag) = self.unsupported_tags().next() {
            return Err(RendererError::UnsupportedHgEncoding { tag: tag.name });
        }
        if let Some(frame) = self.frames.iter().find(|frame| {
            !frame.tags.iter().any(|tag| {
                matches!(
                    tag.kind,
                    HgTagKind::NativeImage | HgTagKind::ImageSlice | HgTagKind::Jpeg
                        | HgTagKind::Wbp | HgTagKind::Alpha
                )
            })
        }) {
            return Err(RendererError::InvalidHgStructure {
                message: format!("HG frame {} has no decodable image payload", frame.id),
            });
        }
        Ok(())
    }

    pub fn frame(&self, id: u32) -> Option<&HgFrameInfo> {
        self.frames.iter().find(|frame| frame.id == id)
    }

    pub fn attribute(&self, frame_id: u32, id: u16) -> Option<[u32; 5]> {
        self.frame(frame_id).and_then(|frame| frame.attribute(id))
    }

    pub fn attributes(&self, frame_id: u32) -> Option<HgFrameAttributes> {
        self.frame(frame_id).map(HgFrameAttributes::from_frame_info)
    }

    /// Builds a frame set from pixels decoded by the formats layer.
    ///
    /// The renderer does not decode HG streams here. The caller supplies one
    /// native payload per inspected frame, and this method attaches the
    /// matching `stdinfo`, frame ID, crop geometry, alpha flag, and every
    /// `atsNNNN` value before handing the frame to the renderer.
    pub fn from_decoded_frames(&self, decoded: &[HgDecodedFrame]) -> Result<RgbaFrameSet> {
        self.require_decodable_pixels()?;
        if decoded.len() != self.frames.len() {
            return Err(RendererError::InvalidHgStructure {
                message: format!(
                    "HG decoded frame count {} does not match inspection frame count {}",
                    decoded.len(),
                    self.frames.len()
                ),
            });
        }
        let mut frames = Vec::with_capacity(decoded.len());
        for (info, decoded) in self.frames.iter().zip(decoded) {
            let metadata = FrameMetadata::from_hg_frame(self.container, info);
            let frame = match decoded.layout {
                HgPixelLayout::Rgba8 => {
                    if info.bit_depth as u16 as i16 != 32 {
                        return Err(RendererError::InvalidHgStructure {
                            message: format!(
                                "HG frame {} supplies RGBA8 pixels for {}-bit metadata",
                                info.id, info.bit_depth
                            ),
                        });
                    }
                    RgbaFrame::from_hg_rgba8_with_attributes(
                        info.width,
                        info.height,
                        &decoded.pixels,
                        metadata,
                        info.attributes_view(),
                    )?
                }
                HgPixelLayout::Bgra8 => {
                    if info.bit_depth as u16 as i16 != 32 {
                        return Err(RendererError::InvalidHgStructure {
                            message: format!(
                                "HG frame {} supplies BGRA8 pixels for {}-bit metadata",
                                info.id, info.bit_depth
                            ),
                        });
                    }
                    RgbaFrame::from_hg_bgra8_with_attributes(
                        info.width,
                        info.height,
                        &decoded.pixels,
                        metadata,
                        info.attributes_view(),
                    )?
                }
                HgPixelLayout::Bgr24 => {
                    if info.bit_depth as u16 as i16 != 24 {
                        return Err(RendererError::InvalidHgStructure {
                            message: format!(
                                "HG frame {} supplies BGR24 pixels for {}-bit metadata",
                                info.id, info.bit_depth
                            ),
                        });
                    }
                    RgbaFrame::from_hg_bgr24_with_attributes(
                        info.width,
                        info.height,
                        &decoded.pixels,
                        metadata,
                        info.attributes_view(),
                    )?
                }
            };
            frames.push(frame);
        }
        RgbaFrameSet::new(frames)
    }
}

/// Inspects HG-2/HG-3 metadata without inventing pixels.
///
/// Native image payloads are reported separately from JPEG/WBP/JPA/alpha and
/// numbered-slice tags. Callers may then route native payloads to the formats
/// decoder or return the structured diagnostic to the host.
pub fn inspect_hg(data: &[u8]) -> Result<HgInspection> {
    if data.len() < 12 {
        return Err(RendererError::InvalidHgStructure {
            message: "truncated file header".into(),
        });
    }
    match &data[..4] {
        b"HG-3" if data[4..12] != [12, 0, 0, 0, 0, 3, 0, 0] => {
            return Err(RendererError::InvalidHgStructure {
                message: "unsupported HG-3 header or version".into(),
            });
        }
        b"HG-2" | b"HG-3" => {},
        _ => return Err(RendererError::Decode { message: "unsupported HG signature".into() }),
    }
    let file = HgFile::parse(data).map_err(|error| RendererError::InvalidHgStructure {
        message: error.to_string(),
    })?;
    HgInspection::from_parsed(data, &file)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum HgPixelLayout {
    Rgba8,
    Bgra8,
    Bgr24,
}

/// Pixel bytes decoded from one native HG image tag, in the matching
/// `HgInspection::frames` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HgDecodedFrame {
    pub layout: HgPixelLayout,
    pub pixels: Vec<u8>,
}

impl HgDecodedFrame {
    pub fn new(layout: HgPixelLayout, pixels: Vec<u8>) -> Self {
        Self { layout, pixels }
    }
}

/// Borrows one encoded HG file and reuses its checked renderer metadata for
/// every requested frame. The format directory must come from these same bytes.
pub struct HgFrameDecoder<'a> {
    encoded: &'a [u8],
    file: &'a HgFile,
    inspection: std::borrow::Cow<'a, HgInspection>,
}

impl<'a> HgFrameDecoder<'a> {
    pub fn new(encoded: &'a [u8], file: &'a HgFile) -> Result<Self> {
        let inspection = HgInspection::from_parsed(encoded, file)?;
        Ok(Self { encoded, file, inspection: std::borrow::Cow::Owned(inspection) })
    }

    /// Reuse the inspection of these exact immutable encoded bytes.
    pub fn with_inspection(encoded: &'a [u8], file: &'a HgFile, inspection: &'a HgInspection) -> Self {
        Self { encoded, file, inspection: std::borrow::Cow::Borrowed(inspection) }
    }

    pub fn decode(&self, frame_index: usize) -> Result<RgbaFrame> {
        if frame_index >= self.file.frames.len() {
            return Err(RendererError::FrameIndexOutOfBounds {
                index: frame_index,
                count: self.file.frames.len(),
            });
        }
        let info = self.inspection.frames.get(frame_index).ok_or_else(||
            RendererError::InvalidHgStructure {
                message: "HG frame metadata and format frame count differ".into(),
            },
        )?;
        let pixels = self.file.decode_frame_rgba8(self.encoded, frame_index)
            .map_err(|error| RendererError::Decode { message: error.to_string() })?;
        let metadata = FrameMetadata::from_hg_frame(self.inspection.container, info);
        let mut frame = RgbaFrame::from_rgba8_with_metadata(info.width, info.height, pixels, metadata)?;
        frame.attributes = info.attributes_view();
        Ok(frame)
    }
}

impl RgbaFrame {
    /// Converts an already-decoded HG BGRA8 frame to the renderer's RGBA8
    /// storage while preserving the container's crop and canvas geometry.
    pub fn from_hg_bgra8(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
    ) -> Result<Self> {
        Self::from_hg_bgra8_with_attributes(
            width,
            height,
            pixels,
            metadata,
            HgFrameAttributes::default(),
        )
    }

    pub fn from_hg_bgra8_with_attributes(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
        attributes: HgFrameAttributes,
    ) -> Result<Self> {
        let expected = rgba_len(width, height)?;
        if pixels.len() != expected {
            return Err(RendererError::BufferLength {
                expected,
                actual: pixels.len(),
            });
        }
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(expected)
            .map_err(|_| RendererError::AllocationFailed { bytes: expected })?;
        for pixel in pixels.chunks_exact(4) {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
        let mut frame = Self::from_rgba8_with_metadata(width, height, rgba, metadata)?;
        frame.attributes = attributes;
        Ok(frame)
    }

    pub fn from_hg_bgra8_with_frame_info(
        pixels: &[u8],
        container: HgContainer,
        info: &HgFrameInfo,
    ) -> Result<Self> {
        Self::from_hg_bgra8_with_attributes(
            info.width,
            info.height,
            pixels,
            FrameMetadata::from_hg_frame(container, info),
            info.attributes_view(),
        )
    }

    pub fn from_hg_rgba8(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
    ) -> Result<Self> {
        Self::from_hg_rgba8_with_attributes(
            width,
            height,
            pixels,
            metadata,
            HgFrameAttributes::default(),
        )
    }

    pub fn from_hg_rgba8_with_attributes(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
        attributes: HgFrameAttributes,
    ) -> Result<Self> {
        let expected = rgba_len(width, height)?;
        if pixels.len() != expected {
            return Err(RendererError::BufferLength {
                expected,
                actual: pixels.len(),
            });
        }
        let mut frame = Self::from_rgba8_with_metadata(width, height, pixels.to_vec(), metadata)?;
        frame.attributes = attributes;
        Ok(frame)
    }

    pub fn from_hg_rgba8_with_frame_info(
        pixels: &[u8],
        container: HgContainer,
        info: &HgFrameInfo,
    ) -> Result<Self> {
        Self::from_hg_rgba8_with_attributes(
            info.width,
            info.height,
            pixels,
            FrameMetadata::from_hg_frame(container, info),
            info.attributes_view(),
        )
    }

    /// Converts a decoded 24-bit HG frame; HG's absent alpha channel is opaque.
    pub fn from_hg_bgr24(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
    ) -> Result<Self> {
        Self::from_hg_bgr24_with_attributes(
            width,
            height,
            pixels,
            metadata,
            HgFrameAttributes::default(),
        )
    }

    pub fn from_hg_bgr24_with_attributes(
        width: u32,
        height: u32,
        pixels: &[u8],
        metadata: FrameMetadata,
        attributes: HgFrameAttributes,
    ) -> Result<Self> {
        let count = alpha_len(width, height)?;
        let expected = count
            .checked_mul(3)
            .ok_or(RendererError::ScaledDimensionsOverflow)?;
        if pixels.len() != expected {
            return Err(RendererError::BufferLength {
                expected,
                actual: pixels.len(),
            });
        }
        let rgba_bytes = count
            .checked_mul(4)
            .ok_or(RendererError::ScaledDimensionsOverflow)?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(rgba_bytes)
            .map_err(|_| RendererError::AllocationFailed { bytes: rgba_bytes })?;
        for pixel in pixels.chunks_exact(3) {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
        let mut frame = Self::from_rgba8_with_metadata(width, height, rgba, metadata)?;
        frame.attributes = attributes;
        Ok(frame)
    }

    pub fn from_hg_bgr24_with_frame_info(
        pixels: &[u8],
        container: HgContainer,
        info: &HgFrameInfo,
    ) -> Result<Self> {
        Self::from_hg_bgr24_with_attributes(
            info.width,
            info.height,
            pixels,
            FrameMetadata::from_hg_frame(container, info),
            info.attributes_view(),
        )
    }

    /// Decodes one HG-2/HG-3 frame, including the non-native HG-3 image tags
    /// used by real game archives. Pixel decoding, including JPEG/WebP and
    /// optional `img_al` masks, is delegated to the formats crate; the
    /// renderer attaches the crop, canvas, base point and frame attributes.
    pub fn decode_hg(encoded: &[u8], selection: AnimationFrameSelection) -> Result<Self> {
        let file = HgFile::parse(encoded).map_err(|error| RendererError::Decode {
            message: error.to_string(),
        })?;
        Self::decode_parsed_hg(encoded, &file, selection)
    }

    /// Decodes a frame from the same encoded bytes used to parse `file`.
    pub fn decode_parsed_hg(encoded: &[u8], file: &HgFile, selection: AnimationFrameSelection) -> Result<Self> {
        let frame_index = match selection {
            AnimationFrameSelection::Index(index) => index,
            AnimationFrameSelection::Id(id) => file
                .frames
                .iter()
                .position(|frame| frame.id == id)
                .ok_or(RendererError::FrameIdNotFound { id })?,
        };
        if frame_index >= file.frames.len() {
            return Err(RendererError::FrameIndexOutOfBounds {
                index: frame_index,
                count: file.frames.len(),
            });
        }
        HgFrameDecoder::new(encoded, file)?.decode(frame_index)
    }

    pub fn encode_hg2(&self) -> Result<Vec<u8>> {
        encode_hg_container(self, HgContainer::Hg2V25)
    }

    pub fn encode_hg2_v20(&self) -> Result<Vec<u8>> {
        encode_hg_container(self, HgContainer::Hg2V20)
    }

    pub fn encode_hg3(&self) -> Result<Vec<u8>> {
        encode_hg_container(self, HgContainer::Hg3V300)
    }
}

impl RgbaFrameSet {
    pub fn encode_hg2(&self) -> Result<Vec<u8>> {
        self.encode_hg2_container(HgContainer::Hg2V25)
    }

    pub fn encode_hg2_v20(&self) -> Result<Vec<u8>> {
        self.encode_hg2_container(HgContainer::Hg2V20)
    }

    fn encode_hg2_container(&self, container: HgContainer) -> Result<Vec<u8>> {
        let mut encoded = Vec::new();
        let mut header = None;
        for frame in &self.frames {
            let bytes = match container {
                HgContainer::Hg2V20 => frame.encode_hg2_v20()?,
                HgContainer::Hg2V25 => frame.encode_hg2()?,
                _ => {
                    return Err(RendererError::InvalidEffectParameter {
                        name: "HG-2 frame set container",
                    });
                }
            };
            if header.is_none() {
                header = Some(bytes[..12].to_vec());
            }
            let mut part = bytes[12..].to_vec();
            let next =
                u32::try_from(part.len()).map_err(|_| RendererError::ScaledDimensionsOverflow)?;
            part[64..68].copy_from_slice(&next.to_le_bytes());
            encoded.push(part);
        }
        let mut output = header.unwrap();
        for (index, mut part) in encoded.into_iter().enumerate() {
            if index + 1 == self.frames.len() {
                part[64..68].copy_from_slice(&0_u32.to_le_bytes());
            }
            output.extend_from_slice(&part);
        }
        Ok(output)
    }

    pub fn encode_hg3(&self) -> Result<Vec<u8>> {
        let mut output = b"HG-3".to_vec();
        output.extend_from_slice(&12_u32.to_le_bytes());
        output.extend_from_slice(&0x300_u32.to_le_bytes());
        for (index, frame) in self.frames.iter().enumerate() {
            let bytes = frame.encode_hg3()?;
            let mut part = bytes[12..].to_vec();
            if index + 1 == self.frames.len() {
                part[..4].copy_from_slice(&0_u32.to_le_bytes());
            } else {
                let next = u32::try_from(part.len())
                    .map_err(|_| RendererError::ScaledDimensionsOverflow)?;
                part[..4].copy_from_slice(&next.to_le_bytes());
            }
            output.extend_from_slice(&part);
        }
        Ok(output)
    }
}

fn encode_hg_container(frame: &RgbaFrame, container: HgContainer) -> Result<Vec<u8>> {
    let metadata = frame.metadata;
    if !frame.attributes.is_empty() && container != HgContainer::Hg3V300 {
        return Err(RendererError::UnsupportedHgAttributes { container });
    }
    let [width, height] = [frame.width, frame.height];
    let [canvas_width, canvas_height] = if metadata.canvas_size == [0, 0] {
        [width, height]
    } else {
        metadata.canvas_size
    };
    if canvas_width == 0
        || canvas_height == 0
        || metadata.offset[0] < 0
        || metadata.offset[1] < 0
        || i64::from(metadata.offset[0]) + i64::from(width) > i64::from(canvas_width)
        || i64::from(metadata.offset[1]) + i64::from(height) > i64::from(canvas_height)
    {
        return Err(RendererError::InvalidHgStructure {
            message: "HG crop and canvas geometry are outside the declared canvas".into(),
        });
    }
    if metadata.bit_depth != 0 && metadata.bit_depth != 32 {
        return Err(RendererError::InvalidHgStructure {
            message: format!("unsupported HG encoder bit depth {}", metadata.bit_depth),
        });
    }
    let mut bgra = Vec::new();
    bgra.try_reserve_exact(frame.pixels.len())
        .map_err(|_| RendererError::AllocationFailed {
            bytes: frame.pixels.len(),
        })?;
    let mut has_alpha = metadata.alpha_flag != 0;
    let mut bounds = [width, height, 0, 0];
    for pixel in frame.pixels.chunks_exact(4) {
        let alpha = pixel[3];
        has_alpha |= alpha != 255;
        let index = bgra.len() / 4;
        if alpha != 0 {
            bounds[0] = bounds[0].min(index as u32 % width);
            bounds[1] = bounds[1].min(index as u32 / width);
            bounds[2] = bounds[2].max(index as u32 % width + 1);
            bounds[3] = bounds[3].max(index as u32 / width + 1);
        }
        if alpha == 0 {
            bgra.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    let mut encode_width = width;
    let mut encode_height = height;
    let mut encode_offset = metadata.offset;
    if matches!(container, HgContainer::Hg2V20 | HgContainer::Hg2V25) {
        if bounds[2] == 0 {
            bounds = [0, 0, width.min(2), height.min(2)];
        }
        let [left, top, right, bottom] = bounds;
        encode_width = right - left;
        encode_height = bottom - top;
        encode_offset = [
            encode_offset[0].wrapping_add(left as i32),
            encode_offset[1].wrapping_add(top as i32),
        ];
        let mut cropped = Vec::new();
        let cropped_len = rgba_len(encode_width, encode_height)?;
        cropped
            .try_reserve_exact(cropped_len)
            .map_err(|_| RendererError::AllocationFailed { bytes: cropped_len })?;
        for y in top..bottom {
            let start = ((y * width + left) as usize) * 4;
            let end = ((y * width + right) as usize) * 4;
            cropped.extend_from_slice(&bgra[start..end]);
        }
        bgra = cropped;
    }
    if i64::from(encode_offset[0]) < 0
        || i64::from(encode_offset[1]) < 0
        || i64::from(encode_offset[0]) + i64::from(encode_width) > i64::from(canvas_width)
        || i64::from(encode_offset[1]) + i64::from(encode_height) > i64::from(canvas_height)
    {
        return Err(RendererError::InvalidHgStructure {
            message: "encoded HG crop and canvas geometry are outside the declared canvas".into(),
        });
    }
    let (literals, commands) = encode_hg_planes(
        &bgra,
        [encode_width, encode_height],
        container == HgContainer::Hg3V300,
    )?;
    let compressed_literals = compress_zlib(&literals)?;
    let compressed_commands = compress_zlib(&commands)?;
    let frame_id = metadata.frame_id.unwrap_or(0);
    let bit_depth = 32_u32;
    let alpha_flag = u32::from(has_alpha);

    match container {
        HgContainer::Hg2V20 => {
            let mut output = b"HG-2".to_vec();
            for value in [
                12,
                0x20,
                encode_width,
                encode_height,
                bit_depth,
                0,
                0,
                compressed_literals.len() as u32,
                literals.len() as u32,
                compressed_commands.len() as u32,
                commands.len() as u32,
                // HG-2 stores the distance from this DWORD (+36) to
                // payload. Version 0x20 has a 68-byte frame header.
                32,
                frame_id,
                canvas_width,
                canvas_height,
                encode_offset[0] as u32,
                encode_offset[1] as u32,
                alpha_flag,
                0,
            ] {
                output.extend_from_slice(&value.to_le_bytes());
            }
            output.extend_from_slice(&compressed_literals);
            output.extend_from_slice(&compressed_commands);
            Ok(output)
        }
        HgContainer::Hg2V25 => {
            let mut output = b"HG-2".to_vec();
            for value in [
                12,
                0x25,
                encode_width,
                encode_height,
                bit_depth,
                0,
                0,
                compressed_literals.len() as u32,
                literals.len() as u32,
                compressed_commands.len() as u32,
                commands.len() as u32,
                40,
                frame_id,
                canvas_width,
                canvas_height,
                encode_offset[0] as u32,
                encode_offset[1] as u32,
                alpha_flag,
                0,
                metadata.base[0] as u32,
                metadata.base[1] as u32,
            ] {
                output.extend_from_slice(&value.to_le_bytes());
            }
            output.extend_from_slice(&compressed_literals);
            output.extend_from_slice(&compressed_commands);
            Ok(output)
        }
        HgContainer::Hg3V300 => {
            let stdinfo = {
                let mut payload = Vec::with_capacity(40);
                for value in [
                    width,
                    height,
                    bit_depth,
                    metadata.offset[0] as u32,
                    metadata.offset[1] as u32,
                    canvas_width,
                    canvas_height,
                    alpha_flag,
                    metadata.base[0] as u32,
                    metadata.base[1] as u32,
                ] {
                    payload.extend_from_slice(&value.to_le_bytes());
                }
                payload
            };
            let mut image_payload =
                Vec::with_capacity(24 + compressed_literals.len() + compressed_commands.len());
            for value in [
                0,
                height,
                compressed_literals.len() as u32,
                literals.len() as u32,
                compressed_commands.len() as u32,
                commands.len() as u32,
            ] {
                image_payload.extend_from_slice(&value.to_le_bytes());
            }
            image_payload.extend_from_slice(&compressed_literals);
            image_payload.extend_from_slice(&compressed_commands);
            let mut output = b"HG-3".to_vec();
            output.extend_from_slice(&12_u32.to_le_bytes());
            output.extend_from_slice(&0x300_u32.to_le_bytes());
            output.extend_from_slice(&0_u32.to_le_bytes());
            output.extend_from_slice(&frame_id.to_le_bytes());
            write_hg3_tag(
                &mut output,
                *b"stdinfo\0",
                16 + stdinfo.len() as u32,
                &stdinfo,
            );
            for (&id, values) in frame.attributes.iter() {
                let name = format!("ats{id:04}");
                let mut tag_name = [0_u8; 8];
                let name_bytes = name.as_bytes();
                if name_bytes.is_empty() || name_bytes.len() > tag_name.len() {
                    return Err(RendererError::InvalidHgStructure {
                        message: format!("HG attribute ID {id} does not fit its tag name"),
                    });
                }
                tag_name[..name_bytes.len()].copy_from_slice(name_bytes);
                let mut payload = Vec::with_capacity(20);
                for value in values {
                    payload.extend_from_slice(&value.to_le_bytes());
                }
                write_hg3_tag(&mut output, tag_name, 36, &payload);
            }
            write_hg3_tag(&mut output, *b"img0000\0", 0, &image_payload);
            Ok(output)
        }
        HgContainer::None | HgContainer::Hg2V10 => Err(RendererError::InvalidEffectParameter {
            name: "HG container",
        }),
    }
}

fn write_hg3_tag(output: &mut Vec<u8>, name: [u8; 8], next: u32, payload: &[u8]) {
    output.extend_from_slice(&name);
    output.extend_from_slice(&next.to_le_bytes());
    output.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    output.extend_from_slice(payload);
}

fn compress_zlib(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(bytes)
        .map_err(|error| RendererError::Decode {
            message: format!("HG compression failed: {error}"),
        })?;
    encoder.finish().map_err(|error| RendererError::Decode {
        message: format!("HG compression failed: {error}"),
    })
}

fn encode_hg_planes(
    pixels: &[u8],
    dimensions: [u32; 2],
    bottom_up: bool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let size = rgba_len(dimensions[0], dimensions[1])?;
    if pixels.len() != size {
        return Err(RendererError::BufferLength {
            expected: size,
            actual: pixels.len(),
        });
    }
    let stride = dimensions[0] as usize * 4;
    let mut deltas = Vec::with_capacity(size);
    if bottom_up {
        for row in pixels.chunks_exact(stride).rev() {
            deltas.extend_from_slice(row);
        }
    } else {
        deltas.extend_from_slice(pixels);
    }
    for index in (stride..size).rev() {
        deltas[index] = deltas[index].wrapping_sub(deltas[index - stride]);
    }
    for index in (4..stride).rev() {
        deltas[index] = deltas[index].wrapping_sub(deltas[index - 4]);
    }
    let padded = size.max(1024);
    let quarter = padded / 4;
    let mut planes = vec![0; padded];
    for (index, pixel) in deltas.chunks_exact(4).enumerate() {
        for (channel, &delta) in pixel.iter().enumerate() {
            let packed = if delta < 128 {
                delta << 1
            } else {
                (!delta << 1) | 1
            };
            for plane in 0..4 {
                planes[plane * quarter + index] |=
                    ((packed >> (6 - plane * 2)) & 3) << (channel * 2);
            }
        }
    }

    let mut writer = HgBitWriter::default();
    let mut copy = planes[0] != 0;
    writer.bit(copy);
    writer.gamma(padded);
    let mut literals = Vec::new();
    let mut start = 0;
    while start < padded {
        let count = planes[start..]
            .iter()
            .take_while(|&&value| (value != 0) == copy)
            .count();
        writer.gamma(count);
        if copy {
            literals.extend_from_slice(&planes[start..start + count]);
        }
        start += count;
        copy = !copy;
    }
    Ok((literals, writer.bytes))
}

#[derive(Default)]
struct HgBitWriter {
    bytes: Vec<u8>,
    position: usize,
}

impl HgBitWriter {
    fn bit(&mut self, value: bool) {
        if self.position.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if value {
            *self.bytes.last_mut().unwrap() |= 1 << (self.position % 8);
        }
        self.position += 1;
    }

    fn gamma(&mut self, value: usize) {
        let highest = usize::BITS - value.leading_zeros() - 1;
        for _ in 0..highest {
            self.bit(false);
        }
        self.bit(true);
        for bit in (0..highest).rev() {
            self.bit(value & (1 << bit) != 0);
        }
    }
}

fn hg_tag_kind(name: [u8; 8]) -> HgTagKind {
    let trimmed = &name[..name.iter().position(|&byte| byte == 0).unwrap_or(8)];
    if name == *b"stdinfo\0" {
        HgTagKind::StandardInfo
    } else if name == *b"img_jpg\0" {
        HgTagKind::Jpeg
    } else if name == *b"img_wbp\0" {
        HgTagKind::Wbp
    } else if name == *b"img_jpa\0" {
        HgTagKind::Jpa
    } else if name == *b"img_al\0\0" {
        HgTagKind::Alpha
    } else if trimmed == b"img0000" {
        HgTagKind::NativeImage
    } else if trimmed.starts_with(b"img")
        && trimmed.len() > 3
        && trimmed[3..].iter().all(u8::is_ascii_digit)
    {
        HgTagKind::ImageSlice
    } else if trimmed.starts_with(b"ats") {
        HgTagKind::Attribute
    } else {
        HgTagKind::Other
    }
}

fn inspect_hg2(parsed: &HgFile) -> Result<HgInspection> {
    if parsed.frames.len() > MAX_HG_FRAMES {
        return Err(RendererError::InvalidHgStructure {
            message: "HG-2 frame count exceeds renderer limit".into(),
        });
    }
    let mut frames = Vec::with_capacity(parsed.frames.len());
    for frame in &parsed.frames {
        if frame.width == 0 || frame.height == 0 {
            return Err(RendererError::InvalidHgStructure {
                message: "HG-2 frame dimensions are zero".into(),
            });
        }
        let image = frame.image.as_ref().ok_or_else(|| RendererError::InvalidHgStructure {
            message: "HG-2 frame has no native image".into(),
        })?;
        let payload = image.compressed_data_length
            .checked_add(image.compressed_command_length)
            .ok_or_else(|| RendererError::InvalidHgStructure {
                message: "HG-2 payload length overflowed".into(),
            })?;
        frames.push(HgFrameInfo {
            id: frame.id,
            offset: frame.frame_offset as usize,
            width: frame.width,
            height: frame.height,
            bit_depth: frame.bit_depth,
            image_offset: frame.offset,
            canvas_size: frame.canvas_size,
            alpha_flag: frame.is_transparent,
            base: frame.base,
            tags: vec![HgTagInfo {
                name: *b"img0000\0",
                kind: HgTagKind::NativeImage,
                offset: image.data_offset as usize,
                length: payload,
            }],
            attributes: BTreeMap::new(),
        });
    }
    Ok(HgInspection {
        container: match parsed.version as u16 {
            0x10 => HgContainer::Hg2V10,
            0x20 => HgContainer::Hg2V20,
            _ => HgContainer::Hg2V25,
        },
        header_size: parsed.header_size,
        version: parsed.version,
        frames,
    })
}

fn inspect_hg3(data: &[u8], parsed: &HgFile) -> Result<HgInspection> {
    let mut frames = Vec::with_capacity(parsed.frames.len().min(MAX_HG_FRAMES));
    let mut tag_count = 0;
    for (index, frame) in parsed.frames.iter().enumerate() {
        if index == MAX_HG_FRAMES {
            return Err(RendererError::InvalidHgStructure {
                message: "HG-3 frame count exceeds renderer limit".into(),
            });
        }
        tag_count += frame.tags.len();
        if tag_count > MAX_HG_TAGS {
            return Err(RendererError::InvalidHgStructure {
                message: "HG-3 tag count exceeds renderer limit".into(),
            });
        }
        let tags: Vec<_> = frame.tags.iter().map(|tag| HgTagInfo {
            name: tag.name,
            kind: hg_tag_kind(tag.name),
            offset: tag.data_offset as usize - 16,
            length: tag.length,
        }).collect();
        if !tags.iter().any(|tag| tag.kind == HgTagKind::StandardInfo) {
            return Err(RendererError::InvalidHgStructure {
                message: "HG-3 frame has no stdinfo tag".into(),
            });
        }
        if frame.width == 0 || frame.height == 0 {
            return Err(RendererError::InvalidHgStructure {
                message: "HG-3 frame dimensions are zero".into(),
            });
        }
        if tags.iter().any(|tag| matches!(tag.kind, HgTagKind::NativeImage | HgTagKind::ImageSlice)) {
            cs2_formats::hg::native_image_slices(frame, data)
                .map_err(|error| RendererError::InvalidHgStructure { message: error.to_string() })?;
        }
        frames.push(HgFrameInfo {
            id: frame.id,
            offset: frame.frame_offset as usize,
            width: frame.width,
            height: frame.height,
            bit_depth: frame.bit_depth,
            image_offset: frame.offset,
            canvas_size: frame.canvas_size,
            alpha_flag: frame.is_transparent,
            base: frame.base,
            tags,
            attributes: frame.attributes.iter()
                .map(|attribute| (attribute.id as u16, attribute.values)).collect(),
        });
    }
    Ok(HgInspection {
        container: HgContainer::Hg3V300,
        header_size: parsed.header_size,
        version: parsed.version,
        frames,
    })
}
