use std::io::{self, BufRead, BufReader, ErrorKind, Read};

use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use liblzma::read::XzDecoder;
use lz4_flex::frame::FrameDecoder;

const PACKED: [&str; 5] = [".gz", ".bz2", ".xz", ".zst", ".lz4"];

pub(crate) fn compressed(name: &str) -> bool {
    PACKED.iter().any(|extension| name.ends_with(extension))
}

pub(crate) fn decoder(name: &str, packed: Box<dyn Read>) -> io::Result<Box<dyn Read>> {
    Ok(if name.ends_with(".gz") {
        Box::new(MultiGzDecoder::new(packed))
    } else if name.ends_with(".bz2") {
        Box::new(MultiBzDecoder::new(packed))
    } else if name.ends_with(".xz") {
        Box::new(XzDecoder::new_multi_decoder(packed))
    } else if name.ends_with(".zst") {
        Box::new(zstd::stream::read::Decoder::new(packed)?)
    } else if name.ends_with(".lz4") {
        Box::new(Lz4(FrameDecoder::new(Source {
            packed: BufReader::new(packed),
            ran_out: false,
        })))
    } else {
        return Err(ErrorKind::Unsupported.into());
    })
}

struct Lz4(FrameDecoder<Source>);

impl Read for Lz4 {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.0.read(into)?;
            if read > 0 || into.is_empty() {
                return Ok(read);
            }
            let source = self.0.get_mut();
            if source.ran_out {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            if source.packed.fill_buf()?.is_empty() {
                return Ok(0);
            }
        }
    }
}

struct Source {
    packed: BufReader<Box<dyn Read>>,
    ran_out: bool,
}

impl Read for Source {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let read = self.packed.read(into)?;
        self.ran_out |= read == 0 && !into.is_empty();
        Ok(read)
    }
}
