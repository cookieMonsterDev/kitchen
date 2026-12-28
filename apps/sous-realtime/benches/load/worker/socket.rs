//! Reads and writes without waiting.

use std::io::{self, ErrorKind, Read, Write};

use mio::net::TcpStream;

/// Writes what the socket has room for, and keeps the rest in `output`.
pub fn send(stream: &mut TcpStream, output: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    if !output.is_empty() {
        output.extend(bytes);
        return Ok(());
    }
    let written = match stream.write(bytes) {
        Err(error) if error.kind() == ErrorKind::WouldBlock => 0,
        result => result?,
    };
    output.extend(&bytes[written..]);
    Ok(())
}

/// Writes what was left, as far as the socket has room.
pub fn flush(stream: &mut TcpStream, output: &mut Vec<u8>) -> io::Result<()> {
    while !output.is_empty() {
        match stream.write(output) {
            Ok(written) => drop(output.drain(..written)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub enum Input {
    Bytes(usize),
    Nothing,
    End,
}

/// Reads once into the buffer, after the bytes that were kept from the last time. Returns the
/// length of both together.
pub fn fill(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    kept: &mut Vec<u8>,
) -> Result<Input, String> {
    let kept_len = kept.len();
    if kept_len >= buffer.len() {
        return Err("a message is larger than the buffer".to_owned());
    }
    buffer[..kept_len].copy_from_slice(kept);
    loop {
        return match stream.read(&mut buffer[kept_len..]) {
            Ok(0) => Ok(Input::End),
            Ok(read_len) => {
                *kept = Vec::new();
                Ok(Input::Bytes(kept_len + read_len))
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(Input::Nothing),
            Err(error) => Err(error.to_string()),
        };
    }
}
