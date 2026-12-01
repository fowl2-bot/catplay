use ::digest::{FixedOutput, HashMarker, Output, OutputSizeUser, Update, typenum::U64};

fn array64_from_vec(data: &[u8]) -> Option<[u8; 64]> {
    <[u8; 64]>::try_from(data).ok()
}

use ring::digest;

/// Adapter ring::SHA512 -> Digest API
#[derive(Clone)]
pub struct RingSha512 {
    ctx: digest::Context,
}

impl OutputSizeUser for RingSha512 {
    type OutputSize = U64;
}

impl Default for RingSha512 {
    fn default() -> Self {
        Self {
            ctx: digest::Context::new(&digest::SHA512),
        }
    }
}

impl Update for RingSha512 {
    fn update(&mut self, data: &[u8]) {
        self.ctx.update(data);
    }
}

impl FixedOutput for RingSha512 {
    fn finalize_into(self, out: &mut Output<Self>) {
        let data = array64_from_vec(self.ctx.finish().as_ref()).unwrap();
        out.copy_from_slice(&data);
    }
}

impl HashMarker for RingSha512 {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha512_known_vector_split_update() {
        // SHA-512("abc"), FIPS 180-4 known answer.
        let expected: [u8; 64] = [
            0xdd, 0xaf, 0x35, 0xa1, 0x93, 0x61, 0x7a, 0xba, 0xcc, 0x41, 0x73, 0x49, 0xae, 0x20, 0x41, 0x31,
            0x12, 0xe6, 0xfa, 0x4e, 0x89, 0xa9, 0x7e, 0xa2, 0x0a, 0x9e, 0xee, 0xe6, 0x4b, 0x55, 0xd3, 0x9a,
            0x21, 0x92, 0x99, 0x2a, 0x27, 0x4f, 0xc1, 0xa8, 0x36, 0xba, 0x3c, 0x23, 0xa3, 0xfe, 0xeb, 0xbd,
            0x45, 0x4d, 0x44, 0x23, 0x64, 0x3c, 0xe8, 0x0e, 0x2a, 0x9a, 0xc9, 0x4f, 0xa5, 0x4c, 0xa4, 0x9f,
        ];
        let mut hash = RingSha512::default();
        hash.update(b"a");
        hash.update(b"bc");
        let mut output = Output::<RingSha512>::default();
        hash.finalize_into(&mut output);
        assert_eq!(output.as_slice(), &expected);
    }
}
