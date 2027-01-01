//! RCP frame decoding from raw network bytes, fed in arbitrary chunks.
//!
//! Invariants: no panic; re-encoding a decoded frame and decoding it again
//! gives the same frame. (Not byte-identical: the CRC field is ignored, and
//! re-encoded as 0, when the CRC flag is clear.)
#![no_main]

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use rstmdb_protocol::{Decoder, Frame};

fuzz_target!(|data: &[u8]| {
    // Whole buffer through Frame::decode, checking the round trip.
    let mut buf = BytesMut::from(data);
    while let Ok(Some(frame)) = Frame::decode(&mut buf) {
        let mut encoded = frame.encode().expect("a decoded frame must re-encode");
        let back = Frame::decode(&mut encoded)
            .expect("re-encoded frame decodes")
            .expect("re-encoded frame is complete");
        assert!(encoded.is_empty(), "re-encoded frame has trailing bytes");
        assert_eq!(back.version, frame.version);
        assert_eq!(back.flags.bits(), frame.flags.bits());
        assert_eq!(back.header_extension, frame.header_extension);
        assert_eq!(back.payload, frame.payload);
    }

    // The same bytes through the streaming decoder, split at the first
    // byte's value, as a socket read might split them.
    let split = data.first().map_or(0, |&b| b as usize).min(data.len());
    let mut decoder = Decoder::new();
    decoder.extend(&data[..split]);
    let _ = decoder.decode_frame();
    decoder.extend(&data[split..]);
    while let Ok(Some(_)) = decoder.decode_frame() {}
});
