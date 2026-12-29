//! Each nonempty seed file holds one raw DEFLATE stream.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

const HEADER: u64 = 8;

pub(super) fn encode_file(
    input: &mut File,
    output: &mut File,
    size: u64,
    limit: u64,
    buffer: &mut [u8],
    digest: &mut blake3::Hasher,
) -> io::Result<u64> {
    let capacity = limit.checked_sub(HEADER).ok_or(ErrorKind::FileTooLarge)?;
    output.write_all(&size.to_le_bytes())?;
    Ok(HEADER + encode(input, output, size, capacity, buffer, digest)?)
}

pub(super) fn read_length(input: &mut File, stored: u64, remaining: u64) -> io::Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    let size = u64::from_le_bytes(bytes);
    if stored <= HEADER || size == 0 || size > remaining {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(size)
}

// The caller has read and charged this file's logical length.
pub(super) fn decode_file(
    input: &mut File,
    output: &mut File,
    stored: u64,
    size: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    decode(input, output, stored - HEADER, size, buffer)
}

fn encode(
    input: &mut File,
    output: &mut File,
    size: u64,
    limit: u64,
    buffer: &mut [u8],
    digest: &mut blake3::Hasher,
) -> io::Result<u64> {
    let mut encoder = Compress::new(Compression::fast(), false);
    stream(input, output, size, buffer, |bytes, out| {
        let before = encoder.total_in();
        let flush = if bytes.is_empty() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = encoder.compress(bytes, out, flush)?;
        if encoder.total_out() > limit {
            return Err(ErrorKind::FileTooLarge.into());
        }
        digest.update(&bytes[..(encoder.total_in() - before) as usize]);
        Ok((status, encoder.total_in(), encoder.total_out()))
    })
}

fn decode(
    input: &mut File,
    output: &mut File,
    stored: u64,
    size: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut decoder = Decompress::new(false);
    let written = stream(input, output, stored, buffer, |bytes, out| {
        let status = decoder
            .decompress(bytes, out, FlushDecompress::None)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        if decoder.total_out() > size {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok((status, decoder.total_in(), decoder.total_out()))
    })?;
    if written != size {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// Drive the codec using its cumulative byte counts. The final chunk may
/// need several more output buffers even after it consumes all its input.
fn stream(
    input: &mut File,
    output: &mut File,
    length: u64,
    buffer: &mut [u8],
    mut step: impl FnMut(&[u8], &mut [u8]) -> io::Result<(Status, u64, u64)>,
) -> io::Result<u64> {
    let (source, destination) = buffer.split_at_mut(buffer.len() / 2);
    if length == 0 || source.is_empty() {
        return Err(ErrorKind::InvalidData.into());
    }
    let (mut consumed, mut written) = (0, 0);
    super::chunks(input, length, source, |mut bytes| {
        loop {
            let (status, read, produced) = step(bytes, destination)?;
            if status == Status::StreamEnd && read != length {
                // Reject trailing bytes, including a second stream.
                return Err(ErrorKind::InvalidData.into());
            }
            if status != Status::StreamEnd && (consumed, written) == (read, produced) {
                // EOF without a final block is a truncated stream.
                return Err(ErrorKind::InvalidData.into());
            }
            output.write_all(&destination[..(produced - written) as usize])?;
            bytes = &bytes[(read - consumed) as usize..];
            (consumed, written) = (read, produced);
            if status == Status::StreamEnd || (bytes.is_empty() && consumed < length) {
                return Ok(());
            }
        }
    })?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};

    use super::*;

    fn file(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.rewind().unwrap();
        file
    }

    #[test]
    fn packed_round_trip_and_exact_reservation() {
        let mut raw = [0; 4097];
        blake3::Hasher::new().finalize_xof().fill(&mut raw);
        let size = raw.len() as u64;
        let mut buffer = [0; 67];
        let mut pack = |limit| {
            let mut packed = file(&[]);
            let mut digest = blake3::Hasher::new();
            let result = encode(
                &mut file(&raw),
                &mut packed,
                size,
                limit,
                &mut buffer,
                &mut digest,
            );
            let len = packed.metadata().unwrap().len();
            assert!(len <= limit);
            if let Ok(stored) = result {
                assert_eq!(stored, len);
                assert_eq!(digest.finalize(), blake3::hash(&raw));
            }
            (result, packed)
        };
        let stored = pack(u64::MAX).0.unwrap();
        assert_eq!(
            pack(stored - 1).0.unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        let (result, mut packed) = pack(stored);
        assert_eq!(result.unwrap(), stored);
        packed.rewind().unwrap();
        let mut restored = file(&[]);
        decode(&mut packed, &mut restored, stored, size, &mut buffer).unwrap();
        assert_eq!(packed.stream_position().unwrap(), stored);
        restored.rewind().unwrap();
        let mut data = Vec::new();
        restored.read_to_end(&mut data).unwrap();
        assert_eq!(data, raw);
    }

    #[test]
    fn packed_requires_one_complete_stream_of_the_declared_size() {
        // A stored block containing "A". Without BFINAL all the expected
        // bytes can be present even though the stream is incomplete.
        let block = [1, 1, 0, 0xfe, 0xff, b'A'];
        let mut partial = block;
        partial[0] = 0;
        let reject = |bytes: &[u8], size| {
            let mut out = file(&[]);
            let stored = bytes.len() as u64;
            assert!(decode(&mut file(bytes), &mut out, stored, size, &mut [0; 12]).is_err());
            assert!(out.metadata().unwrap().len() <= size);
        };
        reject(&partial, 1);
        reject(&block[..5], 1);
        reject(&block.repeat(2), 1);
        reject(&block, 2);
        reject(&[0xff], 1);

        let mut packed = file(&[]);
        let mut buffer = [0; 128];
        let size = 64 * 1024;
        let stored = encode(
            &mut file(&vec![0; size as usize]),
            &mut packed,
            size,
            1024,
            &mut buffer,
            &mut blake3::Hasher::new(),
        )
        .unwrap();
        packed.rewind().unwrap();
        let mut out = file(&[]);
        assert!(decode(&mut packed, &mut out, stored, 129, &mut buffer).is_err());
        assert!(out.metadata().unwrap().len() <= 129);
    }
}
