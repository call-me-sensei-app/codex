#![cfg(test)]

use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol::FsReadFileResponse;
use codex_app_server_protocol::RequestId;
use pretty_assertions::assert_eq;

#[test]
fn file_read_writes_the_same_json_line_directly() {
    let mut output = BufWriter::with_capacity(FILE_RESPONSE_BUFFER_SIZE, Vec::new());
    let mut expected = Vec::new();
    for len in [0, 1, 2, FILE_RESPONSE_BUFFER_SIZE + 1] {
        let data: Vec<_> = (1..=u8::MAX).cycle().take(len).collect();
        let id = RequestId::String("id\"\n".to_string());
        let eager = OutgoingResponse {
            id: id.clone(),
            result: FsReadFileResponse {
                data_base64: STANDARD.encode(&data),
            },
        };
        serde_json::to_writer(&mut expected, &eager).expect("serialize eager response");
        expected.push(b'\n');

        let message = OutgoingMessage::Response(OutgoingResponse {
            id,
            result: Box::new(ClientResponsePayload::FsReadFileBytes(FsReadFileBytes {
                data,
            })),
        });
        let message = StdoutMessage::new(message).expect("file response");
        assert!(matches!(message, StdoutMessage::FileRead(_)));
        message.write_to(&mut output).expect("write file response");
        assert_eq!(output.get_ref(), &expected);
    }
}

#[test]
fn drain_stdout_queue_coalesces_bursts_and_honors_barriers() {
    struct CountingWriter {
        bytes: Vec<u8>,
        write_calls: usize,
    }
    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
            self.write_calls += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> IoResult<()> {
            Ok(())
        }
    }

    let (tx, rx) = mpsc::channel(16);
    let (ack_tx, mut ack_rx) = oneshot::channel();
    let mut ack_tx = Some(ack_tx);
    for i in 0..8 {
        let ack = if i == 7 { ack_tx.take() } else { None };
        tx.try_send((StdoutMessage::Line(format!("{{\"i\":{i}}}\n")), ack))
            .expect("enqueue item");
    }
    drop(tx);

    let mut sink = CountingWriter {
        bytes: Vec::new(),
        write_calls: 0,
    };
    drain_stdout_queue(rx, &mut sink).expect("drain queue");

    assert!(ack_rx.try_recv().is_ok());
    assert_eq!(sink.write_calls, 1);
    let expected: String = (0..8).map(|i| format!("{{\"i\":{i}}}\n")).collect();
    assert_eq!(String::from_utf8(sink.bytes).expect("utf8"), expected);
}
