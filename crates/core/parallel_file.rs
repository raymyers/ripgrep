/*!
Parallel search of a single large file.

The file is cut into fixed size chunks. A chunk owns every line that *starts*
inside of it. Chunks are read with positioned reads, searched independently and
printed in file order.

This only handles the common, plain line oriented case. Everything else returns
`None` so that the caller can use the serial search instead.
*/

use crate::flags::{HiArgs, SearchMode};

/// Files smaller than this are searched serially.
#[cfg(unix)]
const MIN_FILE_LEN: u64 = 2 << 20;
/// The nominal size of each chunk.
#[cfg(unix)]
const CHUNK_LEN: u64 = 1 << 20;

#[cfg(not(unix))]
pub(crate) fn try_search(
    _: &HiArgs,
    _: SearchMode,
) -> anyhow::Result<Option<bool>> {
    Ok(None)
}

/// Try to search a single file in parallel. Returns `None` when the search is
/// not eligible, in which case nothing has been printed.
#[cfg(unix)]
pub(crate) fn try_search(
    args: &HiArgs,
    mode: SearchMode,
) -> anyhow::Result<Option<bool>> {
    use std::{fs::File, io, sync::mpsc};

    let Some((path, threads)) = args.parallel_file(mode) else {
        return Ok(None);
    };
    // Any error before we print anything is reported by the serial search.
    let Ok(file) = File::open(path) else { return Ok(None) };
    let Ok(meta) = file.metadata() else { return Ok(None) };
    if !meta.is_file() || meta.len() < MIN_FILE_LEN {
        return Ok(None);
    }
    let len = meta.len();
    let chunks = usize::try_from(len.div_ceil(CHUNK_LEN))?;
    let threads = threads.min(chunks);
    let Ok(Some(lines_before)) = prescan(&file, len, chunks, threads) else {
        return Ok(None);
    };

    log::debug!("searching {chunks} chunks with {threads} threads");
    let matcher = args.matcher()?;
    let searcher = args.searcher()?;
    let bufwtr = args.chunk_buffer_writer();
    let mut matched = false;
    std::thread::scope(|scope| -> anyhow::Result<()> {
        let mut receivers = Vec::with_capacity(threads);
        for worker in 0..threads {
            // Each worker owns every `threads`th chunk and has its own small
            // queue, which both orders the output and bounds memory use.
            let (tx, rx) = mpsc::sync_channel(2);
            receivers.push(rx);
            let (file, lines_before) = (&file, &lines_before);
            let (bufwtr, matcher) = (&bufwtr, matcher.clone());
            let mut searcher = searcher.clone();
            scope.spawn(move || {
                let mut data = vec![];
                for i in (worker..chunks).step_by(threads) {
                    let result = read_lines(file, len, i, &mut data).and_then(
                        |start| {
                            let Some((offset, range)) = start else {
                                return Ok((false, None));
                            };
                            let nominal = i as u64 * CHUNK_LEN;
                            let lines =
                                lines_before[i] + u64::from(offset > nominal);
                            searcher.set_slice_position(offset, lines);
                            let mut printer =
                                args.printer(mode, bufwtr.buffer());
                            let found = crate::search::search_slice(
                                &matcher,
                                &mut searcher,
                                &mut printer,
                                path,
                                &data[range],
                            )?;
                            let buf = std::mem::replace(
                                printer.get_mut(),
                                bufwtr.buffer(),
                            );
                            Ok((found, Some(buf)))
                        },
                    );
                    if tx.send(result).is_err() {
                        break;
                    }
                }
            });
        }
        for i in 0..chunks {
            let (found, buf) = receivers[i % threads].recv()??;
            matched |= found;
            if let Some(buf) = buf {
                bufwtr.print(&buf)?;
            }
        }
        Ok(())
    })
    .or_else(|err| match err.downcast_ref::<io::Error>() {
        // A broken pipe means graceful termination.
        Some(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        _ => Err(err.context(path.display().to_string())),
    })?;
    Ok(Some(matched))
}

/// Count the lines preceding each chunk. Returns `None` if the file should be
/// searched serially, either because it has a byte order mark or because it
/// contains a NUL byte and so is subject to binary detection.
#[cfg(unix)]
fn prescan(
    file: &std::fs::File,
    len: u64,
    chunks: usize,
    threads: usize,
) -> std::io::Result<Option<Vec<u64>>> {
    use std::{
        os::unix::fs::FileExt,
        sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    };

    let mut bom = [0; 3];
    file.read_exact_at(&mut bom, 0)?;
    if bom.starts_with(b"\xFF\xFE")
        || bom.starts_with(b"\xFE\xFF")
        || bom.starts_with(b"\xEF\xBB\xBF")
    {
        return Ok(None);
    }

    let next = AtomicUsize::new(0);
    let binary = AtomicBool::new(false);
    let counts: Vec<AtomicU64> =
        (0..chunks).map(|_| AtomicU64::new(0)).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> std::io::Result<()> {
                    let mut data = vec![0; CHUNK_LEN as usize];
                    while !binary.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= chunks {
                            break;
                        }
                        let start = i as u64 * CHUNK_LEN;
                        let n = CHUNK_LEN.min(len - start) as usize;
                        file.read_exact_at(&mut data[..n], start)?;
                        if memchr::memchr(0, &data[..n]).is_some() {
                            binary.store(true, Ordering::Relaxed);
                        }
                        let count =
                            memchr::memchr_iter(b'\n', &data[..n]).count();
                        counts[i].store(count as u64, Ordering::Relaxed);
                    }
                    Ok(())
                })
            })
            .collect();
        handles.into_iter().try_for_each(|h| h.join().unwrap())
    })?;
    if binary.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut total = 0;
    Ok(Some(
        counts
            .into_iter()
            .map(|count| {
                let before = total;
                total += count.into_inner();
                before
            })
            .collect(),
    ))
}

/// Read the lines starting in chunk `i` into `data`. Returns the file offset
/// of the first such line and where the lines are in `data`, or `None` if no
/// line starts in this chunk.
#[cfg(unix)]
fn read_lines(
    file: &std::fs::File,
    len: u64,
    i: usize,
    data: &mut Vec<u8>,
) -> std::io::Result<Option<(u64, std::ops::Range<usize>)>> {
    use std::os::unix::fs::FileExt;

    let nominal = i as u64 * CHUNK_LEN;
    // Include the preceding byte to learn whether a line starts at `nominal`.
    let base = nominal.saturating_sub(1);
    let end = len.min(nominal + CHUNK_LEN);
    data.resize((end - base) as usize, 0);
    file.read_exact_at(data, base)?;

    let start = if i == 0 {
        0
    } else {
        match memchr::memchr(b'\n', data) {
            Some(nl) if nl + 1 < data.len() => nl + 1,
            _ => return Ok(None),
        }
    };
    // Extend the buffer until the last owned line is complete.
    let mut search_from = data.len() - 1;
    let stop = loop {
        if let Some(nl) = memchr::memchr(b'\n', &data[search_from..]) {
            break search_from + nl + 1;
        }
        let have = base + data.len() as u64;
        if have == len {
            break data.len();
        }
        search_from = data.len();
        let more = (64 << 10).min(len - have) as usize;
        data.resize(search_from + more, 0);
        file.read_exact_at(&mut data[search_from..], have)?;
    };
    Ok(Some((base + start as u64, start..stop)))
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs::File, path::PathBuf};

    use super::*;

    const C: usize = CHUNK_LEN as usize;

    /// A file which is removed when dropped.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, contents: &[u8]) -> TempFile {
            let path = std::env::temp_dir()
                .join(format!("rg-parallel-{}-{name}", std::process::id()));
            std::fs::write(&path, contents).unwrap();
            TempFile(path)
        }

        fn open(&self) -> File {
            File::open(&self.0).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// `len` bytes without any line terminator, except at `newlines`.
    fn with_newlines(len: usize, newlines: &[usize]) -> Vec<u8> {
        let mut data = vec![b'a'; len];
        for &i in newlines {
            data[i] = b'\n';
        }
        data
    }

    fn inputs() -> Vec<Vec<u8>> {
        vec![
            // Terminators on and around chunk boundaries.
            with_newlines(3 * C + 100, &[C - 2, 2 * C - 1, 3 * C]),
            with_newlines(3 * C, &[C - 1, C, 3 * C - 1]),
            with_newlines(2 * C + 1, &[C + 1]),
            // No terminator at all, and lines spanning whole chunks.
            with_newlines(2 * C + 5, &[]),
            with_newlines(5 * C, &[10, 4 * C + 70_000]),
            // Many short lines, without a final terminator.
            b"short line\n".repeat(300_000)[..3 * C - 3].to_vec(),
        ]
    }

    fn chunk_count(data: &[u8]) -> usize {
        data.len().div_ceil(C)
    }

    #[test]
    fn chunks_partition_the_lines() {
        for (n, data) in inputs().into_iter().enumerate() {
            let file = TempFile::new(&format!("read-{n}"), &data);
            let (file, mut buf) = (file.open(), vec![]);
            let mut next = 0;
            for i in 0..chunk_count(&data) {
                let len = data.len() as u64;
                let lines = read_lines(&file, len, i, &mut buf).unwrap();
                let Some((offset, range)) = lines else { continue };
                let (offset, piece) = (offset as usize, &buf[range]);
                assert_eq!(next, offset, "input {n}, chunk {i}");
                assert!(offset >= i * C && offset < (i + 1) * C);
                assert!(piece == &data[offset..offset + piece.len()]);
                next = offset + piece.len();
                assert!(next == data.len() || data[next - 1] == b'\n');
            }
            assert_eq!(data.len(), next, "input {n}");
        }
    }

    #[test]
    fn prescan_counts_preceding_lines() {
        for (n, data) in inputs().into_iter().enumerate() {
            let file = TempFile::new(&format!("count-{n}"), &data);
            let chunks = chunk_count(&data);
            let got = prescan(&file.open(), data.len() as u64, chunks, 3)
                .unwrap()
                .unwrap();
            let expected: Vec<u64> = (0..chunks)
                .map(|i| {
                    data[..i * C].iter().filter(|&&b| b == b'\n').count()
                        as u64
                })
                .collect();
            assert_eq!(expected, got, "input {n}");
        }
    }

    #[test]
    fn prescan_declines_binary_and_byte_order_marks() {
        let text = b"line\n".repeat(600_000);
        let scan = |name: &str, data: &[u8]| {
            let file = TempFile::new(name, data);
            let len = data.len() as u64;
            prescan(&file.open(), len, chunk_count(data), 2).unwrap()
        };
        assert!(scan("text", &text).is_some());
        for at in [0, C, text.len() - 1] {
            let mut data = text.clone();
            data[at] = 0;
            assert!(scan("nul", &data).is_none(), "NUL at {at}");
        }
        for bom in [&b"\xFF\xFE"[..], b"\xFE\xFF", b"\xEF\xBB\xBF"] {
            let data = [bom, &text].concat();
            assert!(scan("bom", &data).is_none(), "{bom:?}");
        }
    }

    #[test]
    fn a_truncated_file_is_an_error() {
        let file = TempFile::new("truncated", b"one\ntwo\n");
        // As if the file had been longer when its length was taken.
        let len = 3 * CHUNK_LEN;
        assert!(read_lines(&file.open(), len, 0, &mut vec![]).is_err());
        assert!(prescan(&file.open(), len, 3, 2).is_err());
    }
}
