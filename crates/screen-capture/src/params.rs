//! The PipeWire params the capture stream negotiates: the format (BGRx DMA-BUF with the LINEAR
//! modifier, no shared-memory fallback), the buffer type and the metadata on each buffer.

use pipewire::spa::{
    self,
    param::{
        ParamType,
        format::{FormatProperties, MediaSubtype, MediaType},
        video::VideoFormat,
    },
    pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer},
    utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes},
};
use std::io::Cursor;
use vaapi_encoder::vpp::DRM_FORMAT_MOD_LINEAR;

/// The modifier we offer: LINEAR as a choice for the compositor to accept (DONT_FIXATE), or
/// fixed after the compositor asked for fixation.
#[derive(Clone, Copy)]
pub(crate) enum ModifierOffer {
    Choice,
    Fixed,
}

/// BGRx DMA-BUF with the LINEAR modifier, any size and rate (no shared-memory fallback).
pub(crate) fn enum_format(modifier: ModifierOffer) -> Vec<u8> {
    let mut object = spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let linear = DRM_FORMAT_MOD_LINEAR as i64;
    object.properties.push(match modifier {
        ModifierOffer::Choice => Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: linear,
                    alternatives: vec![linear],
                },
            ))),
        },
        ModifierOffer::Fixed => Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(linear),
        },
    });
    serialize(object)
}

/// Buffers must be DMA-BUFs.
pub(crate) fn buffers_param() -> Vec<u8> {
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Int(1 << spa::sys::SPA_DATA_DmaBuf),
        }],
    })
}

/// Metadata on every buffer: the header (its pts feeds the encoder in 3c) and up to 16 damage
/// regions.
pub(crate) fn meta_params() -> Vec<Vec<u8>> {
    let meta = |kind: u32, size: Value| {
        serialize(Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: ParamType::Meta.as_raw(),
            properties: vec![
                Property {
                    key: spa::sys::SPA_PARAM_META_type,
                    flags: PropertyFlags::empty(),
                    value: Value::Id(spa::utils::Id(kind)),
                },
                Property {
                    key: spa::sys::SPA_PARAM_META_size,
                    flags: PropertyFlags::empty(),
                    value: size,
                },
            ],
        })
    };
    let header = size_of::<spa::sys::spa_meta_header>() as i32;
    let region = size_of::<spa::sys::spa_meta_region>() as i32;
    vec![
        meta(spa::sys::SPA_META_Header, Value::Int(header)),
        meta(
            spa::sys::SPA_META_VideoDamage,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 16 * region,
                    min: region,
                    max: 16 * region,
                },
            ))),
        ),
    ]
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializing a pod built here cannot fail")
        .0
        .into_inner()
}

pub(crate) fn pods(bytes: &[Vec<u8>]) -> Vec<&Pod> {
    bytes
        .iter()
        .map(|b| Pod::from_bytes(b).expect("bytes come from PodSerializer"))
        .collect()
}
