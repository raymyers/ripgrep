# Closing the gap with bgrep

Three optimizations on top of ripgrep 16.0.0 (master at `496a9db`), compared
against `bgrep` 0.1.9. All are safe Rust.

| # | Optimization | Helps | Where |
|---|---|---|---|
| 1 | Choose a line filter by sampling | Regexes whose prefix is on most lines | `crates/regex/src/literal.rs` |
| 2 | Skip ASCII for non-ASCII patterns | `\p{Greek}` and similar over ASCII text | `crates/regex/src/literal.rs` |
| 3 | Search one large file in parallel | Single file, default threads | `crates/core/parallel_file.rs` |

## Results

Geomean of fork time / bgrep time over the 28-case suite. Below 1.0 means
ripgrep is faster.

| Build | `-j1` | Default threads |
|---|---:|---:|
| Unmodified master | 1.109x | 1.323x |
| + 1 and 2 | 1.030x | 1.268x |
| + 3 | 1.030x | 0.818x |

The target was a geomean within 5% at both settings, which is met. It is not
met per case: at `-j1`, 23 of 28 cases are still more than 5% slower, and the
Linux kernel tree subset averages 1.137x.

These numbers are exploratory: macOS on ARM, 10 CPUs, a loaded machine (the
quiet gate failed), and no Linux run. The "unmodified master" row comes from an
earlier session than the other two, so compare it with care. In that session the
build with 1 and 2 measured 1.029x and 1.320x.

## 1. Choose a line filter by sampling

### Problem

For `svc-(0[0-9]|1[0-5]).*ms=[89][0-9]{2}`, the regex engine accelerates on the
prefix `svc-`, which is on every line of the log. `grep-regex` does not look for
other literals when the regex is already accelerated, so the engine does full
work on each line. The selective text is later in the pattern: `ms=8` and `ms=9`.

### Approach

Build a small literal set from each later position in the top-level
concatenation. Every match contains a member of every set, so each one is a
sound line filter. Then count which lines each would pass in the first 64 KiB of
data, and use the sparsest, but only if it passes fewer than a quarter of them.

Building the candidates:

```rust
let mut extractor = hir::literal::Extractor::new();
extractor.limit_total(8);
let mut seen: Vec<Vec<Literal>> = vec![];
let mut filters = vec![];
for start in 1..parts.len() {
    let suffix = Hir::concat(parts[start..].to_vec());
    let seq = extractor.extract(&suffix);
    let Some(lits) = seq.literals() else { continue };
    if lits.is_empty()
        || lits.len() > 8
        || lits.iter().any(|l| l.len() < 3)
        || seen.iter().any(|s| s == lits)
    {
        continue;
    }
    seen.push(lits.to_vec());
    let alts =
        lits.iter().map(|l| Hir::literal(l.as_bytes())).collect();
    let re = Regex::builder()
        .configure(Regex::config().utf8_empty(false))
        .build_from_hir(&Hir::alternation(alts))
        .map_err(Error::regex)?;
    filters.push(re);
    // ... stop after 8 filters
}
```

Picking one, once per matcher:

```rust
/// The filter to use, if one rejects enough lines to be worth running.
/// The decision is made once, on the first large enough haystack.
pub(crate) fn pick(&self, haystack: &[u8], term: u8) -> Option<&Regex> {
    if self.choice.get().is_none() && haystack.len() < Self::MIN_SAMPLE {
        return None;
    }
    let choice = *self.choice.get_or_init(|| {
        let sample = &haystack[..haystack.len().min(Self::SAMPLE)];
        let end = sample.iter().rposition(|&b| b == term)?;
        let sample = &sample[..=end];
        let lines = sample.iter().filter(|&&b| b == term).count();
        let hit_lines = |re: &Regex| {
            let (mut at, mut hits) = (0, 0);
            while let Some(m) = re.search_half(&Input::new(&sample[at..]))
            {
                hits += 1;
                let from = at + m.offset();
                match sample[from..].iter().position(|&b| b == term) {
                    Some(i) => at = from + i + 1,
                    None => break,
                }
            }
            hits
        };
        let (best, hits) = self
            .filters
            .iter()
            .map(hit_lines)
            .enumerate()
            .min_by_key(|&(_, hits)| hits)?;
        log::debug!("adaptive filter {best}: {hits} of {lines} lines");
        (hits * 4 < lines).then_some(best)
    });
    choice.map(|i| &self.filters[i])
}
```

### What did not work

- Removing the `is_accelerated()` early return alone changed nothing, because the
  existing extractor still picked `svc-`.
- Ranking literals by static byte rarity made this search slower (67.8 ms
  against 53.3 ms), because it settled on `ms=`, which is on every line. It also
  slowed one kernel tree case from 2.6 s to 4.0 s. Only the data can say how
  selective a literal is.

### Effect (`-j1`, 50 MB log, ms)

| Pattern | bgrep | master | fork |
|---|---:|---:|---:|
| `svc-(0[0-9]\|1[0-5]).*ms=[89][0-9]{2}` | 22.5 | 54.2 | 24.7 |
| `svc-(…).*trace=0` | 82.1 | 57.3 | 32.0 |

## 2. Skip ASCII for non-ASCII patterns

### Problem

`\p{Greek}` has no useful literal, so the regex ran over the whole Linux tree,
which is almost entirely ASCII. No ASCII byte can be part of a match.

### Approach

From the parsed pattern, derive a set of non-ASCII UTF-8 lead bytes of which at
least one is in every match.

Only the first byte of each literal is considered, so `café` gets no filter
while `é` does. That loses speed, not matches.

```rust
/// A set of non-ASCII bytes, at least one of which is in every match.
fn required_high_bytes(hir: &Hir) -> Option<[bool; 256]> {
    use regex_syntax::hir::HirKind::*;

    if hir.properties().minimum_len().unwrap_or(0) == 0 {
        return None;
    }
    let first = first_bytes(hir);
    if first[..128].iter().all(|&b| !b) {
        return Some(first);
    }
    match *hir.kind() {
        Capture(ref cap) => required_high_bytes(&cap.sub),
        Repetition(ref rep) if rep.min > 0 => required_high_bytes(&rep.sub),
        Concat(ref hirs) => hirs.iter().find_map(required_high_bytes),
        Alternation(ref hirs) => {
            let mut all = [false; 256];
            for hir in hirs {
                merge(&mut all, &required_high_bytes(hir)?);
            }
            Some(all)
        }
        _ => None,
    }
}

// ...

/// Every byte that a non-empty match of `hir` can start with.
fn first_bytes(hir: &Hir) -> [bool; 256] {
    use regex_syntax::hir::HirKind::*;

    let mut set = [false; 256];
    let lead = |c: char| c.encode_utf8(&mut [0; 4]).as_bytes()[0];
    match *hir.kind() {
        Empty | Look(_) => {}
        Literal(hir::Literal(ref bytes)) => {
            if let Some(&b) = bytes.first() {
                set[b as usize] = true;
            }
        }
        Class(hir::Class::Unicode(ref cls)) => {
            for r in cls.iter() {
                // UTF-8 lead bytes increase with the codepoint.
                for b in lead(r.start())..=lead(r.end()) {
                    set[b as usize] = true;
                }
            }
        }
        Class(hir::Class::Bytes(ref cls)) => {
            for r in cls.iter() {
                for b in r.start()..=r.end() {
                    set[b as usize] = true;
                }
            }
        }
        Capture(ref cap) => set = first_bytes(&cap.sub),
        Repetition(ref rep) => set = first_bytes(&rep.sub),
        Concat(ref hirs) => {
            for hir in hirs {
                merge(&mut set, &first_bytes(hir));
                if hir.properties().minimum_len().unwrap_or(0) > 0 {
                    break;
                }
            }
        }
        Alternation(ref hirs) => {
            for hir in hirs {
                merge(&mut set, &first_bytes(hir));
            }
        }
    }
    set
}
```

Then skip 64-byte chunks that are entirely ASCII. The OR-fold has no branch per
byte, so the compiler can vectorize it.

```rust
/// The offset of the first byte that could belong to a match.
pub(crate) fn find(&self, haystack: &[u8]) -> Option<usize> {
    const CHUNK: usize = 64;
    for (i, chunk) in haystack.chunks(CHUNK).enumerate() {
        // Branch-free, so that the compiler vectorizes it.
        if chunk.iter().fold(0, |acc, &b| acc | b).is_ascii() {
            continue;
        }
        if let Some(j) = chunk.iter().position(|&b| self.set[b as usize]) {
            return Some(i * CHUNK + j);
        }
    }
    None
}
```

On text that is mostly non-ASCII, the filter passes nearly every line and only
adds work (about 17% slower on dense Japanese and Greek files). A sampling guard
turns it off there:

```rust
/// Whether to keep using this filter. In text that is mostly non-ASCII,
/// nearly every line is a candidate and the regex alone is faster. Decided
/// once, on the first large enough haystack; until then, yes.
pub(crate) fn worthwhile(&self, haystack: &[u8], term: u8) -> bool {
    if let Some(&yes) = self.worthwhile.get() {
        return yes;
    }
    if haystack.len() < AdaptiveFilter::MIN_SAMPLE {
        return true;
    }
    *self.worthwhile.get_or_init(|| {
        let len = haystack.len().min(AdaptiveFilter::SAMPLE);
        let mut lines = 0;
        let mut hits = 0;
        for line in haystack[..len].split_inclusive(|&b| b == term) {
            lines += 1;
            hits += usize::from(self.find(line).is_some());
        }
        log::debug!("high byte filter: {hits} of {lines} lines");
        hits * 4 < lines
    })
}
```

### Wiring 1 and 2 into the matcher

Both apply only when `grep-regex` has no fast line regex of its own. They return
`Candidate` lines, which the searcher then confirms with the real regex.

```rust
if let Some(ref filter) = self.high_byte_filter
    && let Some(term) = self.config.line_terminator
    && filter.worthwhile(haystack, term.as_byte())
{
    return Ok(filter
        .find(haystack)
        .map(LineMatchKind::Candidate));
}
let filter = self.adaptive_filter.as_ref().and_then(|f| {
    let term = self.config.line_terminator?;
    f.pick(haystack, term.as_byte())
});
match filter {
    Some(regex) => regex
        .search_half(&Input::new(haystack))
        .map(|hm| LineMatchKind::Candidate(hm.offset())),
    None => self
        .shortest_match(haystack)?
        .map(LineMatchKind::Confirmed),
}
```

### Effect (`-j1`, Linux tree, seconds)

| Case | bgrep | master | fork |
|---|---:|---:|---:|
| `linux_05_greek` | 2.07 | 4.68 | 2.22 |
| `linux_06_greek_i` | 2.10 | 4.72 | 2.26 |

At high thread counts on macOS the gain disappears or reverses (`\p{Greek}` at
8 and 10 threads was slower than master), with system time rising sharply. My
guess is kernel file access contention; it has not been profiled.

## 3. Search one large file in parallel

### Problem

ripgrep parallelizes across files, and forces one thread when given one file.
bgrep splits a large file between threads.

### When it applies

Only a plain line search of one regular file of at least 2 MiB. Everything else
uses the serial path.

```rust
let eligible = self.file_threads > 1
    && matches!(mode, SearchMode::Standard)
    && !self.quiet
    && self.stats.is_none()
    && self.paths.is_one_file
    && !(self.heading && self.with_filename)
    && !self.multiline
    && !self.null_data
    && !self.stop_on_nonmatch
    && !self.search_zip
    && self.pre.is_none()
    && self.max_count.is_none()
    && self.max_bytes.is_none()
    && matches!(self.encoding, EncodingMode::Auto)
    && matches!(
        self.context,
        ContextMode::Limited(ref c) if c.get() == (0, 0)
    );
let path = self.paths.paths.first()?;
let stdin = path.as_os_str() == "-";
(eligible && !stdin).then(|| (path.as_path(), self.file_threads))
```

### Chunking

The file is cut into 1 MiB chunks. A chunk owns every line that starts inside
it, so it reads one byte early to see whether a line starts at its first byte,
and reads past its end to finish its last line.

```rust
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
```

It uses positioned reads (`read_exact_at`), so it needs no `unsafe` and does not
depend on memory maps, which ripgrep does not use on macOS.

### First pass: line numbers and binary files

A parallel pass counts newlines per chunk, giving each chunk its starting line
number. It also looks for NUL bytes. If there is one, or the file starts with a
byte order mark, the whole search falls back to serial before anything has been
printed.

```rust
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
```

### Second pass: search and print in order

Worker `w` handles chunks `w`, `w + threads`, and so on, and sends each result
down its own bounded channel. The main thread reads the channels round-robin,
which gives file order and limits how far workers can run ahead.

```rust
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
```

Broken pipe handling follows the scope and is left out here.

### Searcher support

Each chunk must report offsets and line numbers relative to the whole file, so
`grep-searcher` gains one method:

```rust
/// Declare that the next slices searched are pieces of a larger haystack
/// which start `byte_offset` bytes and `lines` lines into it. Byte offsets
/// and line numbers are reported relative to the larger haystack. Since a
/// piece cannot start with a byte order mark, BOM sniffing is disabled.
pub fn set_slice_position(&mut self, byte_offset: u64, lines: u64) {
    self.config.start_byte_offset = byte_offset;
    self.config.start_lines = lines;
    self.config.bom_sniffing = false;
}

// ...

let line_number = if searcher.config.line_number {
    Some(1 + searcher.config.start_lines)
} else {
    None
};
```

`Core` also starts `absolute_byte_offset` from `start_byte_offset`, for `-b`.

### Effect (default threads, 1 GB subtitle file)

| Case | bgrep (ms) | before (ms) | after (ms) |
|---|---:|---:|---:|
| `subs_06_alt5_i` | 110.7 | 384.4 | 86.6 |
| `subs_07_w_holmes_w` | 115.7 | 121.5 | 51.7 |
| `subs_08_w5_x7` | 362.5 | 1872.6 | 293.6 |

Over the 12 single-file cases the geomean went from 1.742x to 0.617x.

## Verification

- `cargo test --release --workspace`: 1401 passed, 0 failed, with and without
  `--features pcre2`.
- Suite output parity with bgrep: 28 of 28 at both thread settings.
- 520 comparisons of serial and parallel output, including lines longer than a
  chunk, newlines on chunk boundaries, NUL bytes and a byte order mark: no
  differences.

The tests added here cover:

| Change | Tests |
|---|---|
| 1 | Which literals are chosen, when the filter is declined, and agreement with line by line matching |
| 2 | Which patterns get the filter, matches at every offset around the 64 byte chunks, the dense text guard, and agreement with line by line matching |
| Searcher offsets | Line numbers, byte offsets and BOM sniffing |
| 3 | Chunks covering each line exactly once, line counts, each fallback to serial, output equal to `-j1`, broken pipes, and reads past the end of a truncated file |

## Limits and open work

- `-c`, context lines, `-m`, multiline and `--stats` still search a single file
  on one thread.
- Parallel search reads the file twice.
- A file that shrinks during a parallel search is reported as an error, where
  the serial search would stop at the new end. Only the low level reads are
  tested for this.
- Memory use of the parallel path has not been reviewed.
- The cause of the remaining `-j1` kernel tree gap is unknown.
