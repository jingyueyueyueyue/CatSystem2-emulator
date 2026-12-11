use std::fmt;

use super::{HgContainer, Rect};

pub type Result<T> = std::result::Result<T, RendererError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererError {
    InvalidDimensions {
        width: u32,
        height: u32,
    },
    BufferLength {
        expected: usize,
        actual: usize,
    },
    DeviceReadbackFailed,
    CoordinateOutOfBounds {
        x: i64,
        y: i64,
        width: u32,
        height: u32,
    },
    RegionOutOfBounds {
        rect: Rect,
        width: u32,
        height: u32,
    },
    InvalidScale {
        scale_x_bits: u32,
        scale_y_bits: u32,
    },
    NonFiniteScale,
    NonFiniteTransform,
    ScaledDimensionsOverflow,
    MaskDimensions {
        mask_width: u32,
        mask_height: u32,
        canvas_width: u32,
        canvas_height: u32,
    },
    ViewportSourceDimensions {
        source_width: u32,
        source_height: u32,
        logical_width: u32,
        logical_height: u32,
    },
    InvalidRegion {
        rect: Rect,
        width: u32,
        height: u32,
    },
    InvalidEffectParameter {
        name: &'static str,
    },
    FrameDimensionsMismatch {
        first_width: u32,
        first_height: u32,
        second_width: u32,
        second_height: u32,
    },
    Decode {
        message: String,
    },
    AllocationFailed {
        bytes: usize,
    },
    InvalidResourceHandle {
        handle: u32,
    },
    ResourceReferenceUnderflow {
        handle: u32,
    },
    ResourceHandleExhausted,
    DuplicateResourceHandle {
        handle: u32,
    },
    ResourceReferenceOverflow {
        handle: u32,
    },
    ResourceLeasePoolMismatch {
        handle: u32,
    },
    InvalidLayerIndex {
        index: usize,
    },
    FrameIndexOutOfBounds {
        index: usize,
        count: usize,
    },
    FrameIdNotFound {
        id: u32,
    },
    AmbiguousFrameId {
        id: u32,
    },
    ConflictingHgAttribute {
        id: u16,
    },
    InvalidHgStructure {
        message: String,
    },
    UnsupportedHgEncoding {
        tag: [u8; 8],
    },
    UnsupportedHgSlice {
        tag: [u8; 8],
    },
    UnsupportedHgAttributes {
        container: HgContainer,
    },
    UnsupportedTextMarker {
        marker: char,
    },
}

impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "dimensions must be non-zero: {width}x{height}")
            }
            Self::BufferLength { expected, actual } => {
                write!(f, "RGBA buffer length is {actual}, expected {expected}")
            }
            Self::DeviceReadbackFailed => write!(f, "could not read the completed device frame"),
            Self::CoordinateOutOfBounds {
                x,
                y,
                width,
                height,
            } => {
                write!(f, "pixel coordinate ({x}, {y}) is outside {width}x{height}")
            }
            Self::RegionOutOfBounds {
                rect,
                width,
                height,
            } => {
                write!(
                    f,
                    "region {rect:?} is outside {width}x{height} and has no drawable pixels"
                )
            }
            Self::InvalidScale {
                scale_x_bits,
                scale_y_bits,
            } => {
                write!(
                    f,
                    "scale must be positive, got {}x{}",
                    f32::from_bits(*scale_x_bits),
                    f32::from_bits(*scale_y_bits)
                )
            }
            Self::NonFiniteScale => f.write_str("scale must be finite and positive"),
            Self::NonFiniteTransform => f.write_str("rotation and pivot values must be finite"),
            Self::ScaledDimensionsOverflow => f.write_str("scaled image dimensions overflow"),
            Self::MaskDimensions {
                mask_width,
                mask_height,
                canvas_width,
                canvas_height,
            } => write!(
                f,
                "mask dimensions {mask_width}x{mask_height} do not match canvas {canvas_width}x{canvas_height}"
            ),
            Self::ViewportSourceDimensions {
                source_width,
                source_height,
                logical_width,
                logical_height,
            } => write!(
                f,
                "viewport expects a {logical_width}x{logical_height} frame, got {source_width}x{source_height}"
            ),
            Self::InvalidRegion {
                rect,
                width,
                height,
            } => write!(
                f,
                "region {rect:?} is outside frame dimensions {width}x{height}"
            ),
            Self::InvalidEffectParameter { name } => {
                write!(f, "invalid renderer effect parameter: {name}")
            }
            Self::FrameDimensionsMismatch {
                first_width,
                first_height,
                second_width,
                second_height,
            } => write!(
                f,
                "frame dimensions {first_width}x{first_height} do not match {second_width}x{second_height}"
            ),
            Self::Decode { message } => write!(f, "image decode failed: {message}"),
            Self::AllocationFailed { bytes } => {
                write!(f, "could not allocate {bytes} bytes for RGBA data")
            }
            Self::InvalidResourceHandle { handle } => {
                write!(f, "invalid renderer resource handle {handle}")
            }
            Self::ResourceReferenceUnderflow { handle } => {
                write!(f, "renderer resource {handle} has no reference to release")
            }
            Self::ResourceHandleExhausted => {
                f.write_str("renderer resource handle space is exhausted")
            }
            Self::DuplicateResourceHandle { handle } => {
                write!(
                    f,
                    "renderer resource handle {handle} appears more than once"
                )
            }
            Self::ResourceReferenceOverflow { handle } => {
                write!(f, "renderer resource {handle} reference count overflowed")
            }
            Self::ResourceLeasePoolMismatch { handle } => {
                write!(
                    f,
                    "renderer resource lease {handle} belongs to another pool"
                )
            }
            Self::InvalidLayerIndex { index } => {
                write!(f, "invalid renderer layer index {index}")
            }
            Self::FrameIndexOutOfBounds { index, count } => {
                write!(f, "animation frame index {index} is outside 0..{count}")
            }
            Self::FrameIdNotFound { id } => {
                write!(f, "animation frame ID {id} was not found")
            }
            Self::AmbiguousFrameId { id } => {
                write!(f, "animation frame ID {id} is ambiguous")
            }
            Self::ConflictingHgAttribute { id } => {
                write!(f, "HG attribute {id} has conflicting values across layers")
            }
            Self::InvalidHgStructure { message } => {
                write!(f, "invalid HG structure: {message}")
            }
            Self::UnsupportedHgEncoding { tag } => {
                write!(f, "unsupported HG image encoding tag {:?}", tag)
            }
            Self::UnsupportedHgSlice { tag } => {
                write!(f, "unsupported HG image slice tag {:?}", tag)
            }
            Self::UnsupportedHgAttributes { container } => {
                write!(f, "HG attributes cannot be represented in {container:?}")
            }
            Self::UnsupportedTextMarker { marker } => {
                write!(f, "unsupported text marker \\{marker}")
            }
        }
    }
}

impl std::error::Error for RendererError {}
