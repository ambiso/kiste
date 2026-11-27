use crate::{
    model::{Descriptor, FilePin},
    storage::{Kind, Object, Store},
    workspace::Workspace,
};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, btree_map::Entry};

struct ChunkUsage {
    raw: usize,
    in_store: bool,
}

pub fn print<'a>(
    workspace: &Workspace,
    remote: Option<&dyn Fn() -> Result<&'a dyn Store>>,
) -> Result<()> {
    let cache = &workspace.state.cache;
    let mut files = BTreeMap::<FilePin, usize>::new();
    for &pin in workspace.desired.values() {
        *files.entry(pin).or_default() += 1;
    }

    let mut referenced = 0u128;
    let mut chunks = BTreeMap::new();
    let mut whole = BTreeMap::new();
    for (pin, file_count) in files {
        let store = match remote {
            Some(connect) if !cache.is_pending(pin)? => Some(connect()?),
            _ => None,
        };
        let key = Object::for_pin(pin);
        let hash = pin.hash();
        if let FilePin::Whole { size, .. } = pin {
            referenced += u128::from(size) * file_count as u128;
            whole.insert(hash, (size, store.is_some()));
            continue;
        }
        let descriptor = match store {
            Some(store) => store
                .get(key)?
                .with_context(|| format!("missing stored descriptor {hash}"))?,
            None => cache.get(key)?.with_context(|| {
                format!(
                    "descriptor {hash} is not cached. Try without --offline or run kiste sync first"
                )
            })?,
        };
        let descriptor =
            Descriptor::parse(&descriptor).with_context(|| format!("read descriptor {hash}"))?;
        referenced += u128::from(descriptor.size) * file_count as u128;
        for chunk in descriptor.chunks {
            match chunks.entry(chunk.sha256) {
                Entry::Vacant(entry) => {
                    entry.insert(ChunkUsage {
                        raw: chunk.size,
                        in_store: store.is_some(),
                    });
                }
                Entry::Occupied(mut entry) => {
                    let usage = entry.get_mut();
                    ensure!(
                        usage.raw == chunk.size,
                        "conflicting raw sizes for chunk {}",
                        chunk.sha256
                    );
                    usage.in_store |= store.is_some();
                }
            }
        }
    }

    let stored_hashes: Vec<_> = chunks
        .iter()
        .filter_map(|(&hash, usage)| usage.in_store.then_some(hash))
        .collect();
    let sizes = match remote {
        Some(connect) if !stored_hashes.is_empty() => {
            connect()?.object_sizes(Kind::Chunk, &stored_hashes)?
        }
        _ => BTreeMap::new(),
    };
    let mut raw = 0u128;
    let mut stored = 0u128;
    let has_whole = !whole.is_empty();
    let stored_whole: Vec<_> = whole
        .iter()
        .filter_map(|(&hash, &(_, in_store))| in_store.then_some(hash))
        .collect();
    let whole_sizes = match remote {
        Some(connect) if !stored_whole.is_empty() => {
            connect()?.object_sizes(Kind::Whole, &stored_whole)?
        }
        _ => BTreeMap::new(),
    };
    for (hash, (size, in_store)) in whole {
        let length = if in_store {
            whole_sizes.get(&hash).copied()
        } else {
            cache.size(Object {
                kind: Kind::Whole,
                hash,
            })?
        };
        ensure!(
            length == Some(size),
            "missing whole file {hash} or unexpected stored size"
        );
        raw += u128::from(size);
        stored += u128::from(size);
    }
    for (hash, usage) in chunks {
        let length = if usage.in_store {
            *sizes
                .get(&hash)
                .with_context(|| format!("missing stored chunk {hash}"))?
        } else {
            cache
                .size(Object {
                    kind: Kind::Chunk,
                    hash,
                })?
                .with_context(|| {
                    format!(
                        "chunk {hash} is not cached. Try without --offline or run kiste sync first"
                    )
                })?
        };
        ensure!(
            (2..=usage.raw as u64 + 1).contains(&length),
            "unexpected stored size for chunk {hash}"
        );
        raw += usage.raw as u128;
        stored += u128::from(length);
    }

    workspace.check_revision()?;
    println!("Referenced files           {}", format_size(referenced));
    println!(
        "{:<27}{} ({})",
        if has_whole {
            "Unique raw objects"
        } else {
            "Unique raw chunks"
        },
        format_size(raw),
        percent_change(referenced, raw)
    );
    println!(
        "{:<27}{} ({})",
        if has_whole {
            "Stored objects"
        } else {
            "Stored chunks"
        },
        format_size(stored),
        percent_change(raw, stored)
    );
    Ok(())
}

fn format_size(bytes: u128) -> String {
    for (power, unit) in [
        (50, "PiB"),
        (40, "TiB"),
        (30, "GiB"),
        (20, "MiB"),
        (10, "KiB"),
    ] {
        let divisor = 1u64 << power;
        if bytes >= u128::from(divisor) {
            return format!("{:.2} {unit}", bytes as f64 / divisor as f64);
        }
    }
    format!("{bytes} B")
}

fn percent_change(before: u128, after: u128) -> String {
    if before == 0 || before == after {
        return "0.0%".to_owned();
    }
    let sign = if after < before { '-' } else { '+' };
    format!(
        "{sign}{:.1}%",
        before.abs_diff(after) as f64 * 100.0 / before as f64
    )
}
