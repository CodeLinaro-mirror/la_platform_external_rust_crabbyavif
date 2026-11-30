// Copyright 2024 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::codecs::Decoder;
use crate::codecs::DecoderConfig;
use crate::decoder::item::Item;
use crate::decoder::CompressionFormat;
use crate::decoder::GridImageHelper;
use crate::image::Image;
use crate::image::YuvRange;
use crate::internal_utils::stream::IStream;
use crate::internal_utils::*;
use crate::parser::mp4box::CodecConfiguration;
use crate::utils::pixels::*;
use crate::*;

use atrace::{trace_method, AtraceTag};
use log::{info, debug, warn, error};

use ndk_sys::bindings::*;

use std::collections::HashSet;
use std::ffi::{CString, CStr};
use std::os::raw::c_char;
use std::ptr;
use std::sync::mpsc;
use std::sync::mpsc::channel;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::sync::mpsc::TryRecvError;
use std::sync::{Mutex, OnceLock};
use std::thread;

#[cfg(android_soong)]
include!(concat!(env!("OUT_DIR"), "/mediaimage2_bindgen.rs"));

// This sub-module is used by non-soong Android builds. It contains the bindings necessary to
// infer the YUV format that comes out of MediaCodec. The C struct source is here:
// https://cs.android.com/android/platform/superproject/main/+/main:frameworks/native/headers/media_plugin/media/hardware/VideoAPI.h;l=60;drc=a68f3a49e36e043b1640fe85010b0005d1bdb875
#[allow(non_camel_case_types, non_snake_case, unused)]
#[cfg(not(android_soong))]
mod android_soong_placeholder {
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct android_MediaImage2_PlaneInfo {
        pub mOffset: u32,
        pub mColInc: i32,
        pub mRowInc: i32,
        pub mHorizSubsampling: u32,
        pub mVertSubsampling: u32,
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    pub(crate) struct android_MediaImage2 {
        pub mType: u32,
        pub mNumPlanes: u32,
        pub mWidth: u32,
        pub mHeight: u32,
        pub mBitDepth: u32,
        pub mBitDepthAllocated: u32,
        pub mPlane: [android_MediaImage2_PlaneInfo; 4usize],
    }

    #[allow(non_upper_case_globals)]
    pub(crate) const android_MediaImage2_Type_MEDIA_IMAGE_TYPE_YUV: u32 = 1;
}

#[cfg(not(android_soong))]
use android_soong_placeholder::*;

#[derive(Debug)]
struct MediaFormat {
    format: *mut AMediaFormat,
}

macro_rules! c_str {
    ($var: ident, $var_tmp:ident, $str:expr) => {
        let $var_tmp = CString::new($str).unwrap();
        let $var = $var_tmp.as_ptr();
    };
}

#[derive(Debug, Default)]
struct PlaneInfo {
    color_format: AndroidMediaCodecOutputColorFormat,
    offset: [isize; 3],
    row_stride: [u32; 3],
    column_stride: [u32; 3],
}

impl PlaneInfo {
    fn pixel_format(&self) -> PixelFormat {
        match self.color_format {
            AndroidMediaCodecOutputColorFormat::P010 => PixelFormat::AndroidP010,
            AndroidMediaCodecOutputColorFormat::Yuv420Flexible => {
                let u_before_v = self.offset[2] == self.offset[1] + 1;
                let v_before_u = self.offset[1] == self.offset[2] + 1;
                let is_nv_format = self.column_stride == [1, 2, 2] && (u_before_v || v_before_u);
                match (is_nv_format, u_before_v) {
                    (true, true) => PixelFormat::AndroidNv12,
                    (true, false) => PixelFormat::AndroidNv21,
                    (false, _) => PixelFormat::Yuv420,
                }
            }
        }
    }

    fn depth(&self) -> u8 {
        match self.color_format {
            AndroidMediaCodecOutputColorFormat::P010 => 16,
            AndroidMediaCodecOutputColorFormat::Yuv420Flexible => 8,
        }
    }
}

impl MediaFormat {
    // These constants are documented in
    // https://developer.android.com/reference/android/media/MediaFormat
    const COLOR_RANGE_LIMITED: i32 = 2;

    const COLOR_STANDARD_BT709: i32 = 1;
    const COLOR_STANDARD_BT601_PAL: i32 = 2;
    const COLOR_STANDARD_BT601_NTSC: i32 = 4;
    const COLOR_STANDARD_BT2020: i32 = 6;

    const COLOR_TRANSFER_LINEAR: i32 = 1;
    const COLOR_TRANSFER_SDR_VIDEO: i32 = 3;
    const COLOR_TRANSFER_HLG: i32 = 7;

    fn get_i32(&self, key: *const c_char) -> Option<i32> {
        let mut value: i32 = 0;
        match unsafe { AMediaFormat_getInt32(self.format, key, &mut value as *mut _) } {
            true => Some(value),
            false => None,
        }
    }

    fn get_i32_from_str(&self, key: &str) -> Option<i32> {
        c_str!(key_str, key_str_tmp, key);
        self.get_i32(key_str)
    }

    fn width(&self) -> AvifResult<i32> {
        self.get_i32(unsafe { AMEDIAFORMAT_KEY_WIDTH })
            .ok_or(AvifError::UnknownError("".into()))
    }

    fn height(&self) -> AvifResult<i32> {
        self.get_i32(unsafe { AMEDIAFORMAT_KEY_HEIGHT })
            .ok_or(AvifError::UnknownError("".into()))
    }

    fn slice_height(&self) -> AvifResult<i32> {
        self.get_i32(unsafe { AMEDIAFORMAT_KEY_SLICE_HEIGHT })
            .ok_or(AvifError::UnknownError("".into()))
    }

    fn stride(&self) -> AvifResult<i32> {
        self.get_i32(unsafe { AMEDIAFORMAT_KEY_STRIDE })
            .ok_or(AvifError::UnknownError("".into()))
    }

    fn color_format(&self) -> AvifResult<i32> {
        self.get_i32(unsafe { AMEDIAFORMAT_KEY_COLOR_FORMAT })
            .ok_or(AvifError::UnknownError("".into()))
    }

    fn color_range(&self) -> YuvRange {
        // color-range is documented but isn't exposed as a constant in the NDK:
        // https://developer.android.com/reference/android/media/MediaFormat#KEY_COLOR_RANGE
        let color_range = self
            .get_i32_from_str("color-range")
            .unwrap_or(Self::COLOR_RANGE_LIMITED);
        if color_range == Self::COLOR_RANGE_LIMITED {
            YuvRange::Limited
        } else {
            YuvRange::Full
        }
    }

    fn color_primaries(&self) -> ColorPrimaries {
        // color-standard is documented but isn't exposed as a constant in the NDK:
        // https://developer.android.com/reference/android/media/MediaFormat#KEY_COLOR_STANDARD
        let color_standard = self.get_i32_from_str("color-standard").unwrap_or(-1);
        match color_standard {
            Self::COLOR_STANDARD_BT709 => ColorPrimaries::Bt709,
            Self::COLOR_STANDARD_BT2020 => ColorPrimaries::Bt2020,
            Self::COLOR_STANDARD_BT601_PAL | Self::COLOR_STANDARD_BT601_NTSC => {
                ColorPrimaries::Bt601
            }
            _ => ColorPrimaries::Unspecified,
        }
    }

    fn transfer_characteristics(&self) -> TransferCharacteristics {
        // color-transfer is documented but isn't exposed as a constant in the NDK:
        // https://developer.android.com/reference/android/media/MediaFormat#KEY_COLOR_TRANSFER
        match self.get_i32_from_str("color-transfer").unwrap_or(-1) {
            Self::COLOR_TRANSFER_LINEAR => TransferCharacteristics::Linear,
            Self::COLOR_TRANSFER_HLG => TransferCharacteristics::Hlg,
            Self::COLOR_TRANSFER_SDR_VIDEO => TransferCharacteristics::Bt601,
            _ => TransferCharacteristics::Unspecified,
        }
    }

    fn guess_plane_info(&self) -> AvifResult<PlaneInfo> {
        let height = self.height()?;
        let slice_height = self.slice_height().unwrap_or(height);
        let stride = self.stride()?;
        let color_format: AndroidMediaCodecOutputColorFormat = self.color_format()?.into();
        let mut plane_info = PlaneInfo {
            color_format,
            ..Default::default()
        };
        match color_format {
            AndroidMediaCodecOutputColorFormat::P010 => {
                plane_info.row_stride = [
                    u32_from_i32(stride)?,
                    u32_from_i32(stride)?,
                    0, // V plane is not used for P010.
                ];
                plane_info.column_stride = [
                    2, 2, 0, // V plane is not used for P010.
                ];
                plane_info.offset = [
                    0,
                    isize_from_i32(stride * slice_height)?,
                    0, // V plane is not used for P010.
                ];
            }
            AndroidMediaCodecOutputColorFormat::Yuv420Flexible => {
                plane_info.row_stride = [
                    u32_from_i32(stride)?,
                    u32_from_i32((stride + 1) / 2)?,
                    u32_from_i32((stride + 1) / 2)?,
                ];
                plane_info.column_stride = [1, 1, 1];
                plane_info.offset[0] = 0;
                plane_info.offset[1] = isize_from_i32(stride * slice_height)?;
                let u_plane_size = isize_from_i32(((stride + 1) / 2) * ((height + 1) / 2))?;
                // When color format is YUV_420_FLEXIBLE, the V plane comes before the U plane.
                plane_info.offset[2] = plane_info.offset[1] - u_plane_size;
            }
        }
        Ok(plane_info)
    }

    fn get_plane_info(&self) -> AvifResult<PlaneInfo> {
        c_str!(key_str, key_str_tmp, "image-data");
        let mut data: *mut std::ffi::c_void = ptr::null_mut();
        let mut size: usize = 0;
        if !unsafe {
            AMediaFormat_getBuffer(
                self.format,
                key_str,
                &mut data as *mut _,
                &mut size as *mut _,
            )
        } {
            return self.guess_plane_info();
        }
        if size != std::mem::size_of::<android_MediaImage2>() {
            return self.guess_plane_info();
        }
        let image_data = unsafe { *(data as *const android_MediaImage2) };
        if image_data.mType != android_MediaImage2_Type_MEDIA_IMAGE_TYPE_YUV {
            return self.guess_plane_info();
        }
        let planes = unsafe { ptr::read_unaligned(ptr::addr_of!(image_data.mPlane)) };
        let mut plane_info = PlaneInfo {
            color_format: self.color_format()?.into(),
            ..Default::default()
        };
        // Clippy suggests using an iterator with an enumerator which does not seem more readable
        // than using explicit indices.
        #[allow(clippy::needless_range_loop)]
        for plane_index in 0usize..3 {
            plane_info.offset[plane_index] = isize_from_u32(planes[plane_index].mOffset)?;
            plane_info.row_stride[plane_index] = u32_from_i32(planes[plane_index].mRowInc)?;
            plane_info.column_stride[plane_index] = u32_from_i32(planes[plane_index].mColInc)?;
        }
        Ok(plane_info)
    }
}

enum CodecInitializer {
    ByName(String),
    ByMimeType(String),
}

#[cfg(android_soong)]
fn prefer_hardware_decoder(config: &DecoderConfig) -> bool {
    let prefer_hw = rustutils::android::system_properties::read_bool(
        "media.stagefright.thumbnail.prefer_hw_codecs",
        false,
    )
    .unwrap_or(false);
    match &config.codec_config {
        CodecConfiguration::Av1(av1_codec_configuration) => {
            // We will return true when all of the below conditions are true:
            // 1) prefer_hw is true.
            // 2) category is not Alpha and category is not Gainmap. We do not prefer hardware for
            //    decoding these categories since they generally tend to be monochrome images and using
            //    hardware for that is unreliable.
            // 3) profile is 0. As of Sep 2024, there are no AV1 hardware decoders that support
            //    anything other than profile 0.
            // 4) depth is 8. Since we query for decoder simply by mime type, there is no way to know
            //    if an AV1 hardware decoder supports 10-bit or not.
            prefer_hw
                && config.category != Category::Alpha
                && config.category != Category::Gainmap
                && config.codec_config.profile() == 0
                && av1_codec_configuration.depth() == 8
        }
        CodecConfiguration::Hevc(_) => {
            // We will return true when one of the following conditions are true:
            // 1) prefer_hw is true.
            // 2) depth is greater than 8. As of Nov 2024, the default HEVC software decoder on Android
            //    only supports 8-bit images.
            prefer_hw || config.depth > 8
        }
        #[cfg(feature = "jpegxl")]
        CodecConfiguration::JpegXl(_) => unreachable!(),
    }
}

fn get_codec_initializers(config: &DecoderConfig) -> Vec<CodecInitializer> {
    #[cfg(android_soong)]
    {
        // Use a specific decoder if it is requested.
        if let Ok(Some(decoder)) =
            rustutils::android::system_properties::read("media.crabbyavif.debug.decoder")
        {
            if !decoder.is_empty() {
                return vec![CodecInitializer::ByName(decoder)];
            }
        }
    }
    let dav1d = String::from("c2.android.av1-dav1d.decoder");
    let hevc = String::from("c2.android.hevc.decoder");
    let heic = String::from(MediaCodec::QTI_HEIC_DECODER);
    let avif = String::from(MediaCodec::QTI_AVIF_DECODER);
    let mime_type = match config.codec_config.compression_format() {
        CompressionFormat::Avif => MediaCodec::AV1_MIME,
        CompressionFormat::Heic => MediaCodec::HEVC_MIME,
        #[cfg(feature = "jpegxl")]
        CompressionFormat::JpegXl => unreachable!(),
    };
    let prefer_hw = false;
    #[cfg(android_soong)]
    let prefer_hw = prefer_hardware_decoder(config);
    let requires_decoder_conversion = config.depth > 8
        && (config.android_mediacodec_output_color_format as i32)
            == (AndroidMediaCodecOutputColorFormat::Yuv420Flexible as i32);

    match (prefer_hw, config.codec_config.compression_format()) {
        (true, CompressionFormat::Heic) => {
            // QCOM HEIC decoder is non-pipelined and does not support color conversion;
            // High bit-depth to 8-bit decode requests fall back to the generic HEVC decoder.
            if requires_decoder_conversion {
                vec![
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                    CodecInitializer::ByName(hevc),
                ]
            } else {
                vec![
                    CodecInitializer::ByName(heic),
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                    CodecInitializer::ByName(hevc),
                ]
            }
        },
        (false, CompressionFormat::Heic) => vec![
            CodecInitializer::ByName(hevc),
            CodecInitializer::ByMimeType(mime_type.to_string()),
        ],
        (true, CompressionFormat::Avif) => {
            // QCOM AVIF decoder is non-pipelined and does not support color conversion;
            // High bit-depth to 8-bit decode requests fall back to generic AV1 decoders.
            if requires_decoder_conversion {
                vec![
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                    CodecInitializer::ByName(dav1d),
                ]
            } else {
                vec![
                    CodecInitializer::ByName(avif),
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                    CodecInitializer::ByName(dav1d),
                ]
            }
        },
        (false, CompressionFormat::Avif) => {
            if requires_decoder_conversion {
                vec![
                    CodecInitializer::ByName(dav1d),
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                ]
            } else {
                vec![
                    CodecInitializer::ByName(avif),
                    CodecInitializer::ByName(dav1d),
                    CodecInitializer::ByMimeType(mime_type.to_string()),
                ]
            }
        },
        #[cfg(feature = "jpegxl")]
        (_, CompressionFormat::JpegXl) => unreachable!(),
    }
}

// HEIF mode constants
#[derive(Debug, Copy, Clone, PartialEq)]
#[repr(i32)]
enum HeifMode {
    None = 0,
    Tile = 1,
    Row = 2,
}

// row-by-row decode feature name constant
const FEATURE_ROW_BY_ROW: &str = "heic-row-by-row-decode";

// Codec features known to be supported, keyed by "codec/feature". Also guards
// AMediaCodecStore_getCodecInfo(), whose lazy init is not thread safe.
static SUPPORTED_FEATURES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

// Messages for thread communication in grid decoding
#[derive(Debug)]
enum ThreadMessage {
    Error(AvifError),
    ExitSignal,
}

// Thread-safe wrapper for MediaCodec pointer
struct ThreadSafeMediaCodec(*mut AMediaCodec);
unsafe impl Send for ThreadSafeMediaCodec {}

#[derive(Default)]
pub struct MediaCodec {
    codec: Option<*mut AMediaCodec>,
    codec_index: usize,
    format: Option<MediaFormat>,
    output_buffer_index: Option<usize>,
    config: Option<DecoderConfig>,
    codec_initializers: Vec<CodecInitializer>,
}

struct MediaCodecThreadWrapper(*mut AMediaCodec);
unsafe impl Send for MediaCodecThreadWrapper {}

impl MediaCodec {
    const AV1_MIME: &str = "video/av01";
    const AVIF_MIME: &str = "image/avif";
    const HEVC_MIME: &str = "video/hevc";
    const HEIC_MIME: &str = "image/vnd.android.heic";
    const QTI_AVIF_DECODER: &str = "c2.qti.avif.decoder";
    const QTI_HEIC_DECODER: &str = "c2.qti.heic.decoder";
    const MAX_RETRIES: u32 = 100;
    const TIMEOUT: u32 = 10000;

    fn initialize_impl(
        &mut self,
        low_latency: bool,
        is_grid: bool,
        grid_image_helper: Option<&mut GridImageHelper>
    ) -> AvifResult<()> {
        let config = self.config.unwrap_ref();
        if self.codec_index >= self.codec_initializers.len() {
            return AvifError::no_codec_available();
        }
        let format = unsafe { AMediaFormat_new() };
        if format.is_null() {
            return AvifError::unknown_error("");
        }
        c_str!(
            mime_type,
            mime_type_tmp,
            match config.codec_config.compression_format() {
                CompressionFormat::Avif => Self::AV1_MIME,
                CompressionFormat::Heic => Self::HEVC_MIME,
                #[cfg(feature = "jpegxl")]
                CompressionFormat::JpegXl => unreachable!(),
            }
        );
        unsafe {
            AMediaFormat_setString(format, AMEDIAFORMAT_KEY_MIME, mime_type);
            AMediaFormat_setInt32(format, AMEDIAFORMAT_KEY_WIDTH, i32_from_u32(config.width)?);
            AMediaFormat_setInt32(
                format,
                AMEDIAFORMAT_KEY_HEIGHT,
                i32_from_u32(config.height)?,
            );
            AMediaFormat_setInt32(
                format,
                AMEDIAFORMAT_KEY_COLOR_FORMAT,
                if config.depth == 8 {
                    // For 8-bit images, always use Yuv420Flexible.
                    AndroidMediaCodecOutputColorFormat::Yuv420Flexible
                } else {
                    // For all other images, use whatever format is requested.
                    config.android_mediacodec_output_color_format
                } as i32,
            );
            if low_latency {
                // low-latency is documented but isn't exposed as a constant in the NDK:
                // https://developer.android.com/reference/android/media/MediaFormat#KEY_LOW_LATENCY
                c_str!(low_latency_str, low_latency_tmp, "low-latency");
                AMediaFormat_setInt32(format, low_latency_str, 1);
            }
            AMediaFormat_setInt32(
                format,
                AMEDIAFORMAT_KEY_MAX_INPUT_SIZE,
                i32_from_usize(config.max_input_size)?,
            );
            let codec_specific_data = config.codec_config.raw_data();
            if !codec_specific_data.is_empty() {
                AMediaFormat_setBuffer(
                    format,
                    AMEDIAFORMAT_KEY_CSD_0,
                    codec_specific_data.as_ptr() as *const _,
                    codec_specific_data.len(),
                );
            }
            // For video codecs, 0 is the highest importance (higher the number lesser the
            // importance). To make codec for images less important, give it a value more than 0.
            c_str!(importance, importance_tmp, "importance");
            AMediaFormat_setInt32(format, importance, 1);
        }

        let codec = match &self.codec_initializers[self.codec_index] {
            CodecInitializer::ByName(name) => {
                if name == Self::QTI_HEIC_DECODER {
                    // overwrite KEY_MIME to image/vnd.android.heic
                    c_str!(heic_mime, heic_mime_tmp, Self::HEIC_MIME);
                    unsafe { AMediaFormat_setString(format, AMEDIAFORMAT_KEY_MIME, heic_mime); }
                } else if name == Self::QTI_AVIF_DECODER {
                    // overwrite KEY_MIME to image/avif
                    c_str!(avif_mime, avif_mime_tmp, Self::AVIF_MIME);
                    unsafe { AMediaFormat_setString(format, AMEDIAFORMAT_KEY_MIME, avif_mime); }
                }
                c_str!(codec_name, codec_name_tmp, name.as_str());
                unsafe { AMediaCodec_createCodecByName(codec_name) }
            }
            CodecInitializer::ByMimeType(mime_type) => {
                c_str!(codec_mime, codec_mime_tmp, mime_type.as_str());
                unsafe { AMediaCodec_createDecoderByType(codec_mime) }
            }
        };
        if codec.is_null() {
            unsafe { AMediaFormat_delete(format) };
            return AvifError::no_codec_available();
        }

        unsafe {
            if config.codec_config.compression_format() == CompressionFormat::Avif {
                c_str!(
                    qti_image_mode_str,
                    qti_image_mode_str_tmp,
                    "vendor.qti-ext-image-mode.value"
                );
                AMediaFormat_setInt32(format, qti_image_mode_str, 1);
                info!("Setting AVIF image mode");
            }
            if !is_grid {
                // No grid mode, single tile
                c_str!(
                    qti_thumbnail_mode_str,
                    qti_thumbnail_mode_str_tmp,
                    "vendor.qti-ext-dec-thumbnail-mode.value"
                );
                c_str!(
                    thumbnail_mode_str,
                    thumbnail_mode_str_tmp,
                    "thumbnail-mode"
                );
                c_str!(
                    num_input_buffers_str,
                    num_input_buffers_str_tmp,
                    "android._num-input-buffers"
                );
                c_str!(
                    num_output_buffers_str,
                    num_output_buffers_str_tmp,
                    "android._num-output-buffers"
                );
                AMediaFormat_setInt32(format, qti_thumbnail_mode_str, 1);
                AMediaFormat_setInt32(format, thumbnail_mode_str, 1);
                AMediaFormat_setInt32(format, num_input_buffers_str, 1);
                AMediaFormat_setInt32(format, num_output_buffers_str, 1);
            } else if config.codec_config.compression_format() == CompressionFormat::Heic {
                // grid + heif
                let helper = match grid_image_helper {
                    Some(h) => h,
                    None => {
                        error!("invalid grid image helper");
                        return Err(AvifError::UnknownError(format!(
                            "invalid grid image helper"
                        )));
                    }
                };
                c_str!(
                    qti_heif_mode_str,
                    qti_heif_mode_str_tmp,
                    "vendor.qti-ext-dec-heif-mode.value"
                );
                // Workaround: row-mode (mode 2) triggers SMMU faults when image
                // dimensions exceed 32256px. Fall back to tile-mode (mode 1) until
                // the FW/driver buffer-size contract for row-mode is fixed.
                const ROW_MODE_MAX_DIM: u32 = 32256;
                let heif_mode = {
                    let (img_w, img_h) = helper.image_dimensions();
                    let mut name_ptr: *mut std::os::raw::c_char = std::ptr::null_mut();
                    if img_w <= ROW_MODE_MAX_DIM && img_h <= ROW_MODE_MAX_DIM &&
                            helper.is_tile_size_aligned_to(512) &&
                            AMediaCodec_getName(codec, &mut name_ptr) == media_status_t_AMEDIA_OK &&
                            !name_ptr.is_null() {
                        let codec_name = CStr::from_ptr(name_ptr).to_str().unwrap();
                        let support = Self::is_feature_support_static(codec_name,
                                FEATURE_ROW_BY_ROW);
                        AMediaCodec_releaseName(codec, name_ptr);
                        if support { HeifMode::Row } else { HeifMode::Tile }
                    } else {
                        HeifMode::Tile
                    }
                };
                AMediaFormat_setInt32(format, qti_heif_mode_str, heif_mode as i32);
                if heif_mode == HeifMode::Row {
                    let (width, height) = helper.image_dimensions();
                    c_str!(
                        qti_heif_res_width_str,
                        qti_heif_res_width_str_tmp,
                        "vendor.qti-ext-heif-resolution.width"
                    );
                    c_str!(
                        qti_heif_res_height_str,
                        qti_heif_res_height_str_tmp,
                        "vendor.qti-ext-heif-resolution.height"
                    );
                    AMediaFormat_setInt32(format, qti_heif_res_width_str, width as i32);
                    AMediaFormat_setInt32(format, qti_heif_res_height_str, height as i32);
                    info!("Setting HEIF image mode {} resolution {}x{}", heif_mode as i32, width, height);
                    helper.update_grid_tile_for_row_mode();
                } else {
                    info!("Setting HEIF image mode {}", heif_mode as i32);
                    // Possibly fallback to non-ROW mode decoder after ROW mode decoding failure.
                    // Reset grid_image_helper to initial values if cached, as ROW mode modified it.
                    helper.reset_grid_tile_if_cached();
                }
            } // else -> grid non heif (maybe avif)
        }

        let status =
            unsafe { AMediaCodec_configure(codec, format, ptr::null_mut(), ptr::null_mut(), 0) };
        if status != media_status_t_AMEDIA_OK {
            unsafe {
                AMediaCodec_delete(codec);
                AMediaFormat_delete(format);
            }
            return AvifError::no_codec_available();
        }
        let status = unsafe { AMediaCodec_start(codec) };
        if status != media_status_t_AMEDIA_OK {
            unsafe {
                AMediaCodec_delete(codec);
                AMediaFormat_delete(format);
            }
            return AvifError::no_codec_available();
        }
        self.codec = Some(codec);
        Ok(())
    }

    fn output_buffer_to_image(
        &self,
        buffer: *mut u8,
        image: &mut Image,
        category: Category,
    ) -> AvifResult<()> {
        if self.format.is_none() {
            return AvifError::unknown_error("format is none");
        }
        let format = self.format.unwrap_ref();
        image.width = format.width()? as u32;
        image.height = format.height()? as u32;
        image.yuv_range = format.color_range();
        let plane_info = format.get_plane_info()?;
        image.depth = plane_info.depth();
        image.yuv_format = plane_info.pixel_format();
        match category {
            Category::Alpha => {
                image.row_bytes[3] = plane_info.row_stride[0];
                image.planes[3] = Some(Pixels::from_raw_pointer(
                    unsafe { buffer.offset(plane_info.offset[0]) },
                    image.depth as u32,
                    image.height,
                    image.row_bytes[3],
                )?);
            }
            _ => {
                image.chroma_sample_position = ChromaSamplePosition::Unknown;
                image.color_primaries = format.color_primaries();
                image.transfer_characteristics = format.transfer_characteristics();
                // MediaCodec does not expose matrix coefficients. Try to infer that based on color
                // primaries to get the most accurate color conversion possible.
                image.matrix_coefficients = match image.color_primaries {
                    ColorPrimaries::Bt601 => MatrixCoefficients::Bt601,
                    ColorPrimaries::Bt709 => MatrixCoefficients::Bt709,
                    ColorPrimaries::Bt2020 => MatrixCoefficients::Bt2020Ncl,
                    _ => MatrixCoefficients::Unspecified,
                };

                if image.yuv_format == PixelFormat::AndroidNv21 {
                    #[cfg(feature = "libyuv")]
                    {
                        // Convert Nv21 images into Nv12 for the following reasons:
                        // * Many of the yuv -> rgb conversions are optimized for Nv12 (Nv21 is also
                        //   missing several cases).
                        // * In Nv21 mode, some hardware decoders (e.g. c2.mtk.av1.decoder) will output
                        //   Nv21 for the first few frames and then switch to Nv12. crabbyavif does not
                        //   support cells within a same image to be of different pixel formats.
                        image.yuv_format = PixelFormat::AndroidNv12;
                        image.allocate_planes(category)?;
                        let planes = image.plane_ptrs_mut();
                        let row_bytes = image.plane_row_bytes()?;
                        if unsafe {
                            libyuv_sys::bindings::NV21ToNV12(
                                buffer.offset(plane_info.offset[0]),
                                i32_from_u32(plane_info.row_stride[0])?,
                                buffer.offset(plane_info.offset[2]),
                                i32_from_u32(plane_info.row_stride[2])?,
                                planes[0],
                                row_bytes[0],
                                planes[1],
                                row_bytes[1],
                                i32_from_u32(image.width)?,
                                i32_from_u32(image.height)?,
                            )
                        } != 0
                        {
                            return AvifError::reformat_failed();
                        }
                    }
                    #[cfg(not(feature = "libyuv"))]
                    {
                        return AvifError::not_implemented();
                    }
                } else {
                    for i in 0usize..3 {
                        if i == 2
                            && matches!(
                                image.yuv_format,
                                PixelFormat::AndroidP010 | PixelFormat::AndroidNv12
                            )
                        {
                            // V plane is not needed for these formats.
                            break;
                        }
                        image.row_bytes[i] = plane_info.row_stride[i];
                        let plane_height =
                            if i == 0 { image.height } else { (image.height + 1) / 2 };
                        image.planes[i] = Some(Pixels::from_raw_pointer(
                            unsafe { buffer.offset(plane_info.offset[i]) },
                            image.depth as u32,
                            plane_height,
                            image.row_bytes[i],
                        )?);
                    }
                }
            }
        }
        Ok(())
    }

    fn enqueue_payload(&self, input_index: isize, payload: &[u8], flags: u32) -> AvifResult<()> {
        Self::enqueue_payload_static(
            self.codec.unwrap(),
            input_index,
            payload,
            flags,
            &self.config.unwrap_ref().codec_config
        )
    }

    // Static version of enqueue_payload for use in threads
    fn enqueue_payload_static(
        codec: *mut AMediaCodec,
        input_index: isize,
        payload: &[u8],
        flags: u32,
        codec_config: &crate::parser::mp4box::CodecConfiguration,
    ) -> AvifResult<()> {
        let mut input_buffer_size: usize = 0;
        let input_buffer = unsafe {
            AMediaCodec_getInputBuffer(
                codec,
                input_index as usize,
                &mut input_buffer_size as *mut _,
            )
        };
        if input_buffer.is_null() {
            return AvifError::unknown_error(format!(
                "input buffer at index {input_index} was null"
            ));
        }

        let hevc_whole_nal_units = Self::hevc_whole_nal_units_static(payload, codec_config)?;
        let codec_payload = match &hevc_whole_nal_units {
            Some(hevc_payload) => hevc_payload,
            None => payload,
        };
        if input_buffer_size < codec_payload.len() {
            return AvifError::unknown_error(format!(
                "input buffer (size {input_buffer_size}) was not big enough. required size: {}",
                codec_payload.len()
            ));
        }
        unsafe {
            ptr::copy_nonoverlapping(codec_payload.as_ptr(), input_buffer, codec_payload.len());

            if AMediaCodec_queueInputBuffer(
                codec,
                usize_from_isize(input_index)?,
                /*offset=*/ 0,
                codec_payload.len(),
                /*pts=*/ 0,
                flags,
            ) != media_status_t_AMEDIA_OK
            {
                return AvifError::unknown_error("");
            }
        }
        Ok(())
    }

    // Input thread main function
    fn input_thread_entry(
        codec: ThreadSafeMediaCodec,
        payloads: Vec<Vec<u8>>,
        output_tx: mpsc::Sender<ThreadMessage>,
        output_rx: mpsc::Receiver<ThreadMessage>,
        codec_config: crate::parser::mp4box::CodecConfiguration,
    ) -> AvifResult<()> {
        info!("Input thread started");

        let codec_ptr = codec.0;
        let last_payload_index = payloads.len() - 1;
        for (payload_index, payload) in payloads.iter().enumerate() {
            loop {
                // Check for exit/error signal before every dequeueInputBuffer call.
                // Previously the check was only in the else branch (when no input buffer
                // was available), so a signal could be missed for many iterations while
                // the codec kept handing out valid slots. Moving the check here bounds
                // the worst-case response latency to one TIMEOUT (10 ms).
                match output_rx.try_recv() {
                    Ok(ThreadMessage::ExitSignal) => {
                        info!("Input thread received exit signal");
                        return Ok(());
                    }
                    Ok(ThreadMessage::Error(e)) => {
                        error!("Input thread received error signal: {:?}", e);
                        return Err(e);
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        error!("Main thread disconnected");
                        return Err(AvifError::UnknownError("Main thread disconnected".into()));
                    }
                    Err(_) => { /* channel empty, continue */ }
                }
                let input_index = unsafe {
                    AMediaCodec_dequeueInputBuffer(codec_ptr, Self::TIMEOUT as _)
                };
                if input_index >= 0 {
                    if let Err(e) = Self::enqueue_payload_static(
                            codec_ptr,
                            input_index,
                            payload,
                            if payload_index == last_payload_index {
                                AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as u32
                            } else {
                                0
                            },
                            &codec_config) {
                        let _ = output_tx.send(ThreadMessage::Error(e));
                        return Err(AvifError::UnknownError("Failed to enqueue payload".into()));
                    }
                    break;
                }
                // dequeueInputBuffer returned TRY_AGAIN_LATER or an error; loop and
                // re-check the exit signal before retrying.
            }
        }
        // Wait for the exit signal from the main thread.
        loop {
            match output_rx.recv() {
                Ok(ThreadMessage::ExitSignal) => {
                    info!("Input thread received exit signal (Normal)");
                    break;
                }
                Err(_) => {
                    info!("Main thread disconnected (Normal)");
                    break;
                }
                _ => {}
            }
        }
        Ok(())
    }

    // Static version of hevc_whole_nal_units for use in threads
    fn hevc_whole_nal_units_static(
        payload: &[u8],
        codec_config: &crate::parser::mp4box::CodecConfiguration
    ) -> AvifResult<Option<Vec<u8>>> {
        if codec_config.compression_format() != CompressionFormat::Heic {
            return Ok(None);
        }
        // For HEVC, MediaCodec expects whole NAL units with each unit prefixed with a start code
        // of "\x00\x00\x00\x01".
        let nal_length_size = codec_config.nal_length_size() as usize;
        let mut offset = 0;
        let mut hevc_payload = Vec::new();
        while offset < payload.len() {
            let payload_slice = &payload[offset..];
            let mut stream = IStream::create(payload_slice);
            let nal_length = usize_from_u64(stream.read_uxx(nal_length_size as u8)?)?;
            let nal_unit_end = checked_add!(nal_length, nal_length_size)?;
            let nal_unit_range = nal_length_size..nal_unit_end;
            check_slice_range(payload_slice.len(), &nal_unit_range)?;
            // Start code.
            hevc_payload.extend_from_slice(&[0, 0, 0, 1]);
            // NAL Unit.
            hevc_payload.extend_from_slice(&payload_slice[nal_unit_range]);
            offset = checked_add!(offset, nal_unit_end)?;
        }
        Ok(Some(hevc_payload))
    }

    // Check if a specific feature is supported by given codec
    fn is_feature_support_static(codec_name: &str, feature_name: &str) -> bool {
        // TODO: Due to NDK limitations, it's not possible to query detailed vendor capability info;
        // only standard AOSP features can be checked via API AMediaCodecInfo_isFeatureSupported().
        // Therefore, this function relies on an AOSP change to add vendor feature into AOSP.
        // Another potential solution is to introduce the jni crate and query detailed vendor
        // capability infos through Java APIs, but this requires more changes.
        let Ok(codec_name_cstr) = CString::new(codec_name) else {
            return false;
        };
        let Ok(feature_name_cstr) = CString::new(feature_name) else {
            return false;
        };
        let mut codec_info: *const AMediaCodecInfo = std::ptr::null();

        // NdkMediaCodecStore.cpp lazily builds process-global containers behind a bare
        // `if (empty())` check with no synchronization, so concurrent decode threads can both
        // enter initCodecInfoMap() and corrupt the same map. Hold the lock across the query;
        // do not add a lock-free fast path over the cache.
        let cache = SUPPORTED_FEATURES.get_or_init(|| Mutex::new(HashSet::new()));
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());

        // Capabilities come from media_codecs*.xml and are fixed for this boot, so a supported
        // result can be cached. Anything else is re-queried, since a negative may only mean the
        // codec info map was not fully built yet.
        let key = format!("{codec_name}/{feature_name}");
        if cache.contains(&key) {
            return true;
        }

        let status = unsafe {
            AMediaCodecStore_getCodecInfo(codec_name_cstr.as_ptr(), &mut codec_info as *mut _)
        };
        if status != media_status_t_AMEDIA_OK || codec_info.is_null() {
            warn!("Failed to get codec info for {}", codec_name);
            return false;
        }
        let supported = unsafe {
            AMediaCodecInfo_isFeatureSupported(codec_info, feature_name_cstr.as_ptr()) == 1
        };
        if supported {
            cache.insert(key);
        }
        supported
    }

    fn get_next_image_impl(
        &mut self,
        payload: &[u8],
        _spatial_id: u8,
        image: &mut Image,
        category: Category,
        signal_eos: bool,
    ) -> AvifResult<()> {
        if self.codec.is_none() {
            self.initialize_impl(/*low_latency=*/ true, /*is_grid=*/ false, None)?;
        }
        let codec = self.codec.unwrap();
        if self.output_buffer_index.is_some() {
            // Release any existing output buffer.
            unsafe {
                AMediaCodec_releaseOutputBuffer(codec, self.output_buffer_index.unwrap(), false);
            }
            // Reset immediately to prevent drop_impl() from releasing the same buffer
            // a second time if this function returns an error before assigning a new index.
            self.output_buffer_index = None;
        }
        let mut retry_count = 0;
        unsafe {
            while retry_count < Self::MAX_RETRIES {
                retry_count += 1;
                let input_index = AMediaCodec_dequeueInputBuffer(codec, Self::TIMEOUT as _);
                if input_index >= 0 {
                    self.enqueue_payload(
                        input_index,
                        payload,
                        if signal_eos { AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as _ } else { 0 },
                    )?;
                    break;
                } else if input_index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                    continue;
                } else {
                    return AvifError::unknown_error(format!("got input index < 0: {input_index}"));
                }
            }
        }
        let mut buffer: Option<*mut u8> = None;
        let mut buffer_size: usize = 0;
        let mut buffer_info = AMediaCodecBufferInfo::default();
        retry_count = 0;
        while retry_count < Self::MAX_RETRIES {
            retry_count += 1;
            unsafe {
                let output_index = AMediaCodec_dequeueOutputBuffer(
                    codec,
                    &mut buffer_info as *mut _,
                    Self::TIMEOUT as _,
                );
                if output_index >= 0 {
                    let output_buffer = AMediaCodec_getOutputBuffer(
                        codec,
                        usize_from_isize(output_index)?,
                        &mut buffer_size as *mut _,
                    );
                    if output_buffer.is_null() {
                        return AvifError::unknown_error("output buffer is null");
                    }
                    buffer = Some(output_buffer);
                    self.output_buffer_index = Some(usize_from_isize(output_index)?);
                    break;
                } else if output_index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize {
                    continue;
                } else if output_index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
                    let format = AMediaCodec_getOutputFormat(codec);
                    if format.is_null() {
                        return AvifError::unknown_error("output format was null");
                    }
                    self.format = Some(MediaFormat { format });
                    continue;
                } else if output_index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                    continue;
                } else {
                    return AvifError::unknown_error(format!(
                        "mediacodec dequeue_output_buffer failed: {output_index}"
                    ));
                }
            }
        }
        if buffer.is_none() {
            return AvifError::unknown_error("did not get buffer from mediacodec");
        }
        self.output_buffer_to_image(buffer.unwrap(), image, category)?;
        Ok(())
    }

    fn enqueue_payloads(
        codec: MediaCodecThreadWrapper,
        payloads: Vec<Vec<u8>>,
        codec_config: CodecConfiguration,
        tx: Sender<()>,
        rx: Receiver<()>,
    ) -> AvifResult<()> {
        let mut payloads_iter = payloads.iter().peekable();
        let codec = codec.0;
        // Try to enqueue input frames to the codec until one of the following conditions is met:
        // 1) All frames have been enqueued.
        // 2) The main thread sent us a signal to exit.
        // 3) If enqueueing a frame caused a fatal error.
        while payloads_iter.peek().is_some() {
            let input_index = unsafe { AMediaCodec_dequeueInputBuffer(codec, 0) };
            if input_index >= 0 {
                let payload = payloads_iter.next().unwrap();
                let res = Self::enqueue_payload_static(
                    codec,
                    input_index,
                    payload,
                    if payloads_iter.peek().is_some() {
                        0
                    } else {
                        AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as u32
                    },
                    &codec_config,
                );
                if res.is_err() {
                    let _ = tx.send(());
                    return res;
                }
            }
            match rx.try_recv() {
                Ok(_) | Err(TryRecvError::Disconnected) => {
                    return Ok(());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn dequeue_frames(
        &mut self,
        grid_image_helper: &mut GridImageHelper,
        rx: Receiver<()>,
    ) -> AvifResult<()> {
        let mut retry_count = 0;
        let codec = self.codec.unwrap();
        while !grid_image_helper.is_grid_complete()? {
            if rx.try_recv().is_ok() {
                return AvifError::unknown_error("input thread error");
            }
            let mut buffer_info = AMediaCodecBufferInfo::default();
            // # Safety: Calling a C function with valid parameters.
            let output_index = unsafe {
                AMediaCodec_dequeueOutputBuffer(
                    codec,
                    &mut buffer_info as *mut _,
                    Self::TIMEOUT as _,
                )
            };
            if output_index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize {
                // Do nothing.
            } else if output_index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
                // # Safety: Calling a C function with valid parameters.
                let format = unsafe { AMediaCodec_getOutputFormat(codec) };
                if format.is_null() {
                    return AvifError::unknown_error("output format was null");
                }
                self.format = Some(MediaFormat { format });
            } else if output_index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                retry_count += 1;
                if retry_count >= Self::MAX_RETRIES {
                    return AvifError::unknown_error("output format was null");
                }
            } else if output_index < 0 {
                return AvifError::unknown_error("");
            } else {
                let mut buffer_size: usize = 0;
                // # Safety: Calling a C function with valid parameters.
                let output_buffer = unsafe {
                    AMediaCodec_getOutputBuffer(
                        codec,
                        output_index as usize,
                        &mut buffer_size as *mut _,
                    )
                };
                if output_buffer.is_null() {
                    return AvifError::unknown_error("output buffer is null");
                }
                let mut cell_image = Image::default();
                self.output_buffer_to_image(
                    output_buffer,
                    &mut cell_image,
                    grid_image_helper.category,
                )?;
                grid_image_helper.copy_from_cell_image(&mut cell_image)?;
                if !grid_image_helper.is_grid_complete()? {
                    // The last output buffer will be released when the codec is dropped.
                    // # Safety: Calling a C function with valid parameters.
                    unsafe {
                        AMediaCodec_releaseOutputBuffer(codec, output_index as _, false);
                    }
                }
            }
        }
        Ok(())
    }

    fn get_next_image_grid_impl(
        &mut self,
        payloads: &[Vec<u8>],
        grid_image_helper: &mut GridImageHelper,
    ) -> AvifResult<()> {
        trace_method!(AtraceTag::Video);
        if self.codec.is_none() {
            self.initialize_impl(
                /*low_latency=*/ false,
                /*is_grid=*/ true,
                Some(grid_image_helper)
            )?;
        }
        let codec = self.codec.unwrap();
        let (input_to_output_tx, input_to_output_rx) = mpsc::channel::<ThreadMessage>();
        let (output_to_input_tx, output_to_input_rx) = mpsc::channel::<ThreadMessage>();

        let payloads_copy: Vec<Vec<u8>> = payloads.try_to_vec()?;
        let codec_config = self.config.unwrap_ref().codec_config.clone();

        let input_thread = {
            let thread_safe_codec = ThreadSafeMediaCodec(codec);
            thread::spawn(move || {
                Self::input_thread_entry(
                    thread_safe_codec,
                    payloads_copy,
                    input_to_output_tx,
                    output_to_input_rx,
                    codec_config)
            })
        };

        let output_result = self.dequeue_grid_output(
            codec,
            grid_image_helper,
            &input_to_output_rx,
        );

        // Always notify the input thread to exit and join it before returning,
        // regardless of success or failure. Dropping a JoinHandle detaches the thread
        // (it keeps running), so any early return without joining could leave the input
        // thread accessing a freed codec pointer after drop_impl() runs (UAF/SIGSEGV).
        // If both output and join fail, report the output error as the root cause.
        let _ = output_to_input_tx.send(ThreadMessage::ExitSignal);
        if let Err(_) = input_thread.join() {
            if output_result.is_ok() {
                return Err(AvifError::UnknownError("Input thread join failed".into()));
            }
        }
        output_result
    }

    // Extracted from get_next_image_grid_impl so all return paths (success and error)
    // converge at a single join point in the caller, preventing input thread leaks.
    fn dequeue_grid_output(
        &mut self,
        codec: *mut AMediaCodec,
        grid_image_helper: &mut GridImageHelper,
        input_to_output_rx: &mpsc::Receiver<ThreadMessage>,
    ) -> AvifResult<()> {
        let mut output_retries = 0;
        while !grid_image_helper.is_grid_complete()? {
            let mut buffer_info = AMediaCodecBufferInfo::default();
            let output_index = unsafe {
                AMediaCodec_dequeueOutputBuffer(
                    codec,
                    &mut buffer_info as *mut _,
                    Self::TIMEOUT as _,
                )
            };
            match output_index {
                index if index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize => {
                    continue;
                }
                index if index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize => {
                    let format = unsafe { AMediaCodec_getOutputFormat(codec) };
                    if format.is_null() {
                        return Err(AvifError::UnknownError("Output format was null".into()));
                    }
                    self.format = Some(MediaFormat { format });
                    continue;
                }
                index if index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize => {
                    output_retries += 1;
                    if output_retries >= Self::MAX_RETRIES {
                        return Err(AvifError::UnknownError("Output max retries exceeded".into()));
                    }
                    match input_to_output_rx.try_recv() {
                        Ok(ThreadMessage::Error(e)) => {
                            error!("Received error from input thread: {:?}", e);
                            return Err(e);
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            error!("Input thread disconnected");
                            return Err(AvifError::UnknownError("Input thread disconnected".into()));
                        }
                        Ok(ThreadMessage::ExitSignal) => { /* Shouldn't come here */ }
                        Err(_) => { /* Nothing to do, ignore */ }
                    }
                    continue;
                }
                index if index < 0 as isize => {
                    return Err(AvifError::UnknownError("Dequeue output buffer failed".into()));
                }
                index => {
                    let mut buffer_size: usize = 0;
                    let output_buffer = unsafe {
                        AMediaCodec_getOutputBuffer(
                            codec,
                            index as usize,
                            &mut buffer_size as *mut _,
                        )
                    };

                    if output_buffer.is_null() {
                        error!("Output buffer is null");
                        return Err(AvifError::UnknownError("Output buffer is null".into()));
                    }

                    let mut cell_image = Image::default();
                    self.output_buffer_to_image(
                        output_buffer,
                        &mut cell_image,
                        grid_image_helper.category,
                    )?;

                    grid_image_helper.copy_from_cell_image(&mut cell_image)?;

                    if !grid_image_helper.is_grid_complete()? {
                        unsafe {
                            // The last output buffer will be released when the codec is dropped.
                            AMediaCodec_releaseOutputBuffer(codec, index as usize, false);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn drop_impl(&mut self) {
        if self.codec.is_some() {
            if self.output_buffer_index.is_some() {
                unsafe {
                    AMediaCodec_releaseOutputBuffer(
                        self.codec.unwrap(),
                        self.output_buffer_index.unwrap(),
                        false,
                    );
                }
                self.output_buffer_index = None;
            }
            unsafe {
                AMediaCodec_stop(self.codec.unwrap());
                AMediaCodec_delete(self.codec.unwrap());
            }
            self.codec = None;
        }
        self.format = None;
    }
}

impl Decoder for MediaCodec {
    fn codec(&self) -> CodecChoice {
        CodecChoice::MediaCodec
    }

    fn initialize(&mut self, config: &DecoderConfig) -> AvifResult<()> {
        self.codec_initializers = get_codec_initializers(config);
        self.config = Some(config.clone());
        // Actual codec initialization will be performed in get_next_image since we may try
        // multiple codecs.
        Ok(())
    }

    fn get_next_image(
        &mut self,
        payload: &[u8],
        spatial_id: u8,
        image: &mut Image,
        category: Category,
        _item: Option<&Item>,
        signal_eos: bool,
    ) -> AvifResult<()> {
        while self.codec_index < self.codec_initializers.len() {
            let res = self.get_next_image_impl(payload, spatial_id, image, category, signal_eos);
            if res.is_ok() {
                return Ok(());
            }
            // Drop the current codec and try the next one.
            self.drop_impl();
            self.codec_index += 1;
        }
        AvifError::unknown_error("all the codecs failed to extract an image")
    }

    fn get_next_image_grid(
        &mut self,
        payloads: &[Vec<u8>],
        _spatial_id: u8,
        grid_image_helper: &mut GridImageHelper,
    ) -> AvifResult<()> {
        let starting_cell_index = grid_image_helper.cell_index;
        while self.codec_index < self.codec_initializers.len() {
            let res = self.get_next_image_grid_impl(payloads, grid_image_helper);
            if res.is_ok() {
                return Ok(());
            }
            // Drop the current codec and try the next one.
            self.drop_impl();
            self.codec_index += 1;
            // Reset the cell_index so that each codec starts from the first cell. Mixing cells
            // between codecs could result in different color formats for each cell which is not
            // supported.
            grid_image_helper.cell_index = starting_cell_index;
        }
        AvifError::unknown_error("all the codecs failed to extract an image")
    }
}

impl MediaCodec {
    fn hevc_whole_nal_units(
        payload: &[u8],
        codec_config: &CodecConfiguration,
    ) -> AvifResult<Option<Vec<u8>>> {
        if codec_config.compression_format() != CompressionFormat::Heic {
            return Ok(None);
        }
        // For HEVC, MediaCodec expects whole NAL units with each unit prefixed with a start code
        // of "\x00\x00\x00\x01".
        let nal_length_size = codec_config.nal_length_size() as usize;
        let mut offset = 0;
        let mut hevc_payload = Vec::new();
        while offset < payload.len() {
            let payload_slice = &payload[offset..];
            let mut stream = IStream::create(payload_slice);
            let nal_length = usize_from_u64(stream.read_uxx(nal_length_size as u8)?)?;
            let nal_unit_end = checked_add!(nal_length, nal_length_size)?;
            let nal_unit_range = nal_length_size..nal_unit_end;
            check_slice_range(payload_slice.len(), &nal_unit_range)?;
            // Start code.
            hevc_payload.extend_from_slice(&[0, 0, 0, 1]);
            // NAL Unit.
            hevc_payload.extend_from_slice(&payload_slice[nal_unit_range]);
            offset = checked_add!(offset, nal_unit_end)?;
        }
        Ok(Some(hevc_payload))
    }
}

impl Drop for MediaFormat {
    fn drop(&mut self) {
        unsafe { AMediaFormat_delete(self.format) };
    }
}

impl Drop for MediaCodec {
    fn drop(&mut self) {
        self.drop_impl();
    }
}
