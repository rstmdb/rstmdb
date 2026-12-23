//! Request decoding as the server does it: the input is the JSON payload of
//! a well-formed frame, decoded into a `Request`, then its params into the
//! typed struct the handler uses for that operation.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rstmdb_protocol::message::*;
use rstmdb_protocol::{Decoder, Encoder, Operation};
use serde_json::{from_value, Value};

fn typed_params(op: &Operation, params: Value) {
    macro_rules! parse {
        ($t:ty) => {{
            let _ = from_value::<$t>(params);
        }};
    }
    match op {
        Operation::Hello => parse!(HelloParams),
        Operation::Auth => parse!(AuthParams),
        Operation::PutMachine => parse!(PutMachineParams),
        Operation::GetMachine => parse!(GetMachineParams),
        Operation::CreateInstance => parse!(CreateInstanceParams),
        Operation::GetInstance => parse!(GetInstanceParams),
        Operation::ListInstances => parse!(ListInstancesParams),
        Operation::ApplyEvent => parse!(ApplyEventParams),
        Operation::Compact => parse!(CompactParams),
        Operation::WatchInstance => parse!(WatchInstanceParams),
        Operation::WatchAll => parse!(WatchAllParams),
        Operation::Unwatch => parse!(UnwatchParams),
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let mut decoder = Decoder::new();
    decoder.extend(&Encoder::encode_raw(data));
    if let Ok(Some(request)) = decoder.decode_request() {
        // A decoded request must survive a round trip through the encoder.
        let encoded = Encoder::encode_request(&request).expect("re-encode request");
        let mut again = Decoder::new();
        again.extend(&encoded);
        let back = again
            .decode_request()
            .expect("decode re-encoded")
            .expect("complete");
        assert_eq!(back.id, request.id);
        assert_eq!(back.op, request.op);
        typed_params(&request.op, request.params);
    }
    // Responses travel the same frames (clients and replicas decode them).
    let mut decoder = Decoder::new();
    decoder.extend(&Encoder::encode_raw(data));
    let _ = decoder.decode_response();
});
