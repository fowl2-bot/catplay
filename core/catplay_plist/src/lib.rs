#![cfg_attr(not(test), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "codec")]
use alloc::string::{String, ToString};
#[cfg(feature = "codec")]
use bytes::BytesMut;
#[cfg(feature = "codec")]
use core::fmt;
#[cfg(feature = "codec")]
use log::trace;
pub mod bplist;
#[cfg(feature = "codec")]
pub mod codec;
#[cfg(feature = "codec")]
extern crate self as catplay_plist;
#[cfg(feature = "codec")]
mod caching_serializer;
#[cfg(feature = "codec")]
mod flex_bool;
#[cfg(feature = "codec")]
mod flex_u64;
#[cfg(feature = "alloc")]
mod plist_byte_array;
#[cfg(feature = "alloc")]
mod pretty_plist;
#[cfg(feature = "alloc")]
mod types;
pub use bplist::wire::xml::encode::Options as XmlWriteOptions;
#[cfg(feature = "codec")]
pub use caching_serializer::CachingSerializer;
#[cfg(feature = "codec")]
pub use flex_bool::FlexBool;
#[cfg(feature = "codec")]
pub use flex_u64::FlexU64;
#[cfg(feature = "alloc")]
pub use plist_byte_array::PlistByteArray;
#[cfg(feature = "alloc")]
pub use pretty_plist::{PLIST_PRETTY_DATA_LIMIT, PrettyPlistValue, pretty_plist_value, pretty_plist_value_with_limit};
#[cfg(feature = "codec")]
pub fn from_value<T: Owned>(value: &Value) -> Result<T, Error> {
    Input::value(value)
        .decode()
        .map_err(|e| Error::message(e.to_string()))
}
#[cfg(feature = "alloc")]
pub use types::{Date, Dictionary, Error, Integer, InvalidXmlDate, Uid, Value};

#[cfg(feature = "codec")]
#[derive(thiserror::Error, Debug, Clone, PartialEq)]
pub enum PlistError {
    #[error("attempted to decode bplist from empty buffer")]
    Empty,
    #[error("unexpected state")]
    UnexpectedState,
    #[error("bplist encode error: {0}")]
    Encode(String),
    #[error("bplist decode error: {0}")]
    Decode(String),
}

#[cfg(feature = "codec")]
pub type PlistResult<T> = Result<T, PlistError>;

#[cfg(feature = "codec")]
fn plist_decode<S: Owned + fmt::Debug>(data: &[u8]) -> PlistResult<S> {
    if data.is_empty() {
        return Err(PlistError::Empty);
    }

    #[cfg(debug_assertions)]
    if log::log_enabled!(log::Level::Trace) {
        match from_bytes::<Value>(data) {
            Ok(raw) => trace!("raw plist data (any undocumented extra keys?):\n{}", pretty_plist_value(&raw)),
            Err(err) => trace!("raw plist parse failed: {err:?}"),
        }
    }
    let decoded = from_bytes::<S>(data)?;

    #[cfg(debug_assertions)]
    trace!("decoded plist data: \n{decoded:?}");

    Ok(decoded)
}

#[cfg(feature = "codec")]
fn plist_encode<S: Encode>(s: &S) -> PlistResult<BytesMut> {
    let mut buf = BytesMut::new();
    plist_encode_into(s, &mut buf)?;
    Ok(buf)
}

#[cfg(feature = "codec")]
fn plist_encode_into<S: Encode>(s: &S, buf: &mut BytesMut) -> PlistResult<()> {
    bplist::ScratchBuffers::default().encode_into(s, buf)
}

#[cfg(feature = "codec")]
pub trait PlistSerializable: Sized {
    fn pdecode(data: &[u8]) -> PlistResult<Self>;
    fn pencode(&self) -> PlistResult<BytesMut>;
    fn pencode_into(&self, buf: &mut BytesMut) -> PlistResult<()>;
}

#[cfg(feature = "codec")]
impl<S: Encode + Owned + fmt::Debug> PlistSerializable for S {
    fn pdecode(data: &[u8]) -> PlistResult<Self> {
        plist_decode(data)
    }

    fn pencode(&self) -> PlistResult<BytesMut> {
        plist_encode(&self)
    }

    fn pencode_into(&self, buf: &mut BytesMut) -> PlistResult<()> {
        plist_encode_into(&self, buf)
    }
}

#[cfg(feature = "codec")]
pub use codec::{Decode, Encode, Input, Parsed, decode::Owned};
#[cfg(feature = "codec")]
/// Decodes binary and XML plists with the local wire readers.
pub fn from_bytes<T: Owned>(data: &[u8]) -> PlistResult<T> {
    if data.is_empty() {
        return Err(PlistError::Empty);
    }
    Parsed::parse(data)
        .and_then(|doc| doc.root().decode())
        .map_err(|e| PlistError::Decode(e.to_string()))
}

#[cfg(feature = "codec")]
/// Encodes binary plist into a caller-owned sink.
pub fn to_writer_binary<W: bplist::wire::encode::Emit, T: Encode + ?Sized>(writer: &mut W, value: &T) -> PlistResult<()>
where
    W::Error: core::error::Error + Send + Sync + 'static,
{
    bplist::ScratchBuffers::default().encode_to_writer(value, writer)
}

#[cfg(feature = "codec")]
/// Converts a serializable value to our owned plist representation.
pub fn to_value<T: Encode + ?Sized>(value: &T) -> Result<Value, Error> {
    codec::encode::to_value(value).map_err(|err| Error::message(err.to_string()))
}

#[cfg(feature = "codec")]
pub fn from_xml_bytes<T: Owned>(bytes: &[u8]) -> Result<T, Error> {
    let value = codec::xml::from_slice(bytes)?;
    from_value(&value)
}

#[cfg(feature = "codec")]
pub fn to_writer_xml<W: bplist::wire::encode::Emit, T: Encode>(writer: &mut W, value: &T) -> Result<(), Error>
where
    W::Error: fmt::Display,
{
    to_writer_xml_with_options(writer, value, &XmlWriteOptions::default())
}

#[cfg(feature = "codec")]
pub fn to_writer_xml_with_options<W: bplist::wire::encode::Emit, T: Encode>(
    writer: &mut W,
    value: &T,
    options: &XmlWriteOptions,
) -> Result<(), Error>
where
    W::Error: fmt::Display,
{
    let value = to_value(value)?;
    codec::xml::to_emitter(&value, *options, |chunk| writer.emit(chunk))
}

#[cfg(feature = "codec")]
#[macro_export]
macro_rules! plist_struct {
    // ===== Braced struct =====
    (
        $vis:vis struct $name:ident $(<$($gen:tt),*>)? { $($body:tt)* }
    ) => {

        #[derive(Debug, Clone, $crate::codec::Plist, Default, PartialEq)]
        $vis struct $name $(<$($gen),*>)? { $($body)* }
    };

    // ===== Tuple struct =====
    (
        $vis:vis struct $name:ident $(<$($gen:tt),*>)? ( $($body:tt)* );
    ) => {
        #[derive(Debug, Clone, $crate::codec::Plist, Default, PartialEq)]
        $vis struct $name $(<$($gen),*>)? ( $($body)* );
    };
}

#[cfg(feature = "codec")]
#[macro_export]
macro_rules! plist_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident $(<$($gen:tt),*>)? $body:tt
    ) => {
        #[derive(Debug, Clone, Copy, $crate::codec::Plist, PartialEq, Eq, Default)]
        $(#[$meta])*
        $vis enum $name $(<$($gen),*>)? $body
    };
}

#[cfg(feature = "codec")]
#[macro_export]
macro_rules! plist_enum_untagged {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident $(<$($gen:tt),*>)? $body:tt
    ) => {
        #[derive(Debug, Clone, $crate::codec::Plist, PartialEq, Default)]
        #[plist(untagged)]
        $(#[$meta])*
        $vis enum $name $(<$($gen),*>)? $body
    };
}

#[cfg(feature = "codec")]
#[macro_export]
macro_rules! plist_enum_repr {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident $(<$($gen:tt),*>)? $body:tt
    ) => {
        #[derive(Debug, Clone, Copy, $crate::codec::Plist, PartialEq, Eq, Default, Hash)]
        #[plist(repr)]
        $(#[$meta])*
        $vis enum $name $(<$($gen),*>)? $body
    };
}

#[cfg(feature = "codec")]
#[macro_export]
macro_rules! plist_bitflags {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident : $ty:ty {
            $($body:tt)*
        }
    ) => {
        bitflags::bitflags! {
            $(#[$meta])*
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
            $vis struct $name : $ty {
                $($body)*
            }
        }

        impl $crate::Encode for $name {
            fn encode<B:$crate::codec::Builder>(&self,b:&mut B,m:$crate::codec::Mode)->Result<Option<B::Item>,$crate::codec::EncodeError>{
                $crate::Encode::encode(&self.bits(),b,m)
            }
        }
        impl<'a> $crate::Decode<'a> for $name {
            fn decode(input:$crate::Input<'a>)->Result<Self,$crate::codec::Error>{
                Ok(Self::from_bits_truncate(input.decode()?))
            }
        }
    };
}

#[cfg(feature = "codec")]
pub mod u64_as_i64 {
    pub fn decode(input: crate::Input<'_>) -> Result<u64, crate::codec::Error> {
        Ok(input.decode::<i64>()? as u64)
    }
    pub fn encode(x: &u64) -> i64 {
        *x as i64
    }
}
#[cfg(feature = "codec")]
pub mod downcast_enum_to_legacy_u64 {
    use bitflags::Flags;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    const MAX_WARNED_HIGH_MASKS: usize = 16;
    // 32-bit atomics are available on 32-bit MIPS, unlike AtomicU64.
    static WARNED_HIGH_MASKS_LO: [AtomicU32; MAX_WARNED_HIGH_MASKS] = [const { AtomicU32::new(0) }; MAX_WARNED_HIGH_MASKS];
    static WARNED_HIGH_MASKS_HI: [AtomicU32; MAX_WARNED_HIGH_MASKS] = [const { AtomicU32::new(0) }; MAX_WARNED_HIGH_MASKS];
    static WARNED_HIGH_MASK_LOCK: AtomicBool = AtomicBool::new(false);
    static SUPPRESSED_HIGH_MASK_WARNING: AtomicBool = AtomicBool::new(false);

    struct WarningLock;

    impl WarningLock {
        fn try_acquire() -> Option<Self> {
            WARNED_HIGH_MASK_LOCK
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .ok()
                .map(|_| Self)
        }
    }

    impl Drop for WarningLock {
        fn drop(&mut self) {
            WARNED_HIGH_MASK_LOCK.store(false, Ordering::Release);
        }
    }

    fn warn_high_bits_dropped(bits: u128, low: u64, high: u64) {
        if high == 0 {
            return;
        }
        let Some(_lock) = WarningLock::try_acquire() else {
            return;
        };
        let high_hi = (high >> 32) as u32;
        let high_lo = high as u32;
        for index in 0..MAX_WARNED_HIGH_MASKS {
            let stored_hi = WARNED_HIGH_MASKS_HI[index].load(Ordering::Relaxed);
            let stored_lo = WARNED_HIGH_MASKS_LO[index].load(Ordering::Relaxed);
            if stored_hi == high_hi && stored_lo == high_lo {
                return;
            }
            if stored_hi == 0 && stored_lo == 0 {
                WARNED_HIGH_MASKS_HI[index].store(high_hi, Ordering::Relaxed);
                WARNED_HIGH_MASKS_LO[index].store(high_lo, Ordering::Relaxed);
                log::warn!(
                    "truncating u128 bitflags mask 0x{bits:032x} to 64-bit wire integer 0x{low:016x}; dropping upper 64 bits 0x{high:016x}"
                );
                return;
            }
        }
        if !SUPPRESSED_HIGH_MASK_WARNING.swap(true, Ordering::Relaxed) {
            log::warn!("suppressing further u128 bitflags truncation warnings after {MAX_WARNED_HIGH_MASKS} distinct upper-bit masks");
        }
    }

    pub fn decode<T: Flags<Bits = u128>>(input: crate::Input<'_>) -> Result<T, crate::codec::Error> {
        Ok(T::from_bits_truncate(u128::from(*input.decode::<crate::FlexU64>()?)))
    }
    pub fn encode<T: Flags<Bits = u128>>(x: &T) -> u64 {
        let bits = x.bits();
        let low = bits as u64;
        let high = (bits >> 64) as u64;
        warn_high_bits_dropped(bits, low, high);
        low
    }
    pub mod option {
        use super::*;
        pub fn decode<T: Flags<Bits = u128>>(input: crate::Input<'_>) -> Result<Option<T>, crate::codec::Error> {
            super::decode(input).map(Some)
        }
        pub fn encode<T: Flags<Bits = u128>>(x: &Option<T>) -> Option<u64> {
            x.as_ref().map(super::encode)
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_warning_state_for_test() {
        let Some(_lock) = WarningLock::try_acquire() else {
            return;
        };
        for index in 0..MAX_WARNED_HIGH_MASKS {
            WARNED_HIGH_MASKS_HI[index].store(0, Ordering::Relaxed);
            WARNED_HIGH_MASKS_LO[index].store(0, Ordering::Relaxed);
        }
        SUPPRESSED_HIGH_MASK_WARNING.store(false, Ordering::Relaxed);
    }

    #[cfg(test)]
    mod warning_tests {
        use super::*;
        use log::{Level, LevelFilter, Log, Metadata, Record};
        use std::sync::Mutex;

        plist_bitflags! {
            struct TestMask: u128 {
                const LOW = 1 << 4;
                const BIT63 = 1 << 63;
            }
        }

        static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

        struct CaptureLogger;

        impl Log for CaptureLogger {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.level() <= Level::Warn
            }

            fn log(&self, record: &Record<'_>) {
                if self.enabled(record.metadata()) {
                    WARNINGS.lock().unwrap().push(format!("{}", record.args()));
                }
            }

            fn flush(&self) {}
        }

        static LOGGER: CaptureLogger = CaptureLogger;

        #[test]
        fn truncation_warning_is_deduplicated_and_bounded() {
            let _ = log::set_logger(&LOGGER);
            log::set_max_level(LevelFilter::Warn);
            reset_warning_state_for_test();
            WARNINGS.lock().unwrap().clear();

            // Low-bit masks, including bit 63, stay fully representable and emit no warning.
            assert_eq!(encode(&TestMask::BIT63), 1u64 << 63);
            assert_eq!(encode(&(TestMask::LOW | TestMask::BIT63)), (1u64 << 4) | (1u64 << 63));
            assert!(WARNINGS.lock().unwrap().is_empty());

            // Repeating one mask warns once. Checked before the table fills, since
            // the cap alone would also bound the total below without deduplication.
            for _ in 0..3 {
                assert_eq!(encode(&TestMask::from_bits_retain(1u128 << 64)), 0);
            }
            assert_eq!(WARNINGS.lock().unwrap().len(), 1);

            // 60 encodes across 20 distinct upper-bit masks: 16 first-seen warnings
            // plus one suppression notice once the 16-mask table is full.
            let mut encodes = 0;
            for _ in 0..3 {
                for bit in 64..84 {
                    let mask = TestMask::from_bits_retain(1u128 << bit);
                    assert_eq!(encode(&mask), 0);
                    encodes += 1;
                }
            }
            assert_eq!(encodes, 60);

            let warnings = WARNINGS.lock().unwrap().clone();
            assert_eq!(warnings.len(), 17, "unexpected warnings: {warnings:#?}");
            assert!(warnings.last().unwrap().contains("suppressing further"));
        }
    }
}
#[cfg(all(test, feature = "codec"))]
mod tests {
    use crate::{PlistByteArray, plist_decode, plist_encode};

    plist_struct! {
         struct InfoMessageResponse {
            pub oem_icon: Option<PlistByteArray>,
        }
    }

    #[test]
    pub fn test() {
        let mut b = InfoMessageResponse::default();
        b.oem_icon
            .replace(PlistByteArray::from(vec![1, 2, 3, 4, 5]));

        let a = plist_encode(&b).unwrap();
        let x: InfoMessageResponse = plist_decode(&a).unwrap();
        assert_eq!(x, b);
    }
}
