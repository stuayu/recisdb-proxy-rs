//! Dropping a decoder must release what libaribb25 allocated: the card
//! connection and the decoder's work buffers. A fake BonCasLink card server
//! stands in for the B-CAS card, so no reader hardware is needed.
#![cfg(not(windows))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use b25_sys::{DecoderOptions, StreamDecoder};

/// Answers every command like a card that accepts the initial setting, and
/// reports each connection the client closes.
fn fake_card_server() -> (String, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (closed_tx, closed_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let closed_tx = closed_tx.clone();
            std::thread::spawn(move || {
                let mut size = [0];
                while stream.read_exact(&mut size).is_ok() {
                    let mut command = vec![0; size[0] as usize];
                    stream.read_exact(&mut command).unwrap();
                    let mut reply = [0u8; 59];
                    reply[4] = 0x21; // return code 0x2100: success
                    reply[57] = 0x90; // SW1 SW2
                    stream.write_all(&[reply.len() as u8]).unwrap();
                    stream.write_all(&reply).unwrap();
                }
                let _ = closed_tx.send(());
            });
        }
    });
    (address, closed_rx)
}

#[test]
fn dropping_a_decoder_releases_the_card_and_buffers() {
    let (address, closed) = fake_card_server();
    b25_sys::set_boncaslink_server(Some(&address)).unwrap();
    let rounds: usize = std::env::var("B25_RELEASE_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    // TS packets without a PAT stay in the decoder's work buffer.
    let mut chunk = vec![0xffu8; 188 * 11_000];
    for packet in chunk.chunks_mut(188) {
        packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    }
    for round in 0..rounds {
        let mut decoder = StreamDecoder::new(DecoderOptions::default()).expect("decoder");
        decoder.write_all(&chunk).unwrap();
        assert!(closed.try_recv().is_err(), "card closed while in use");
        drop(decoder);
        closed
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("round {round}: the card was not disconnected"));
    }
    b25_sys::set_boncaslink_server(None).unwrap();
}
