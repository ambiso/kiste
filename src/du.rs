use crate::{
    model::{Descriptor, Hash},
    storage::{Kind, Object, Store},
    workspace::Workspace,
};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, btree_map::Entry};

pub fn print(workspace: &Workspace, store: Option<&dyn Store>) -> Result<()> {
    let cache = &workspace.state.cache;
    let mut files = BTreeMap::<Hash, usize>::new();
    for &hash in workspace.desired.values() {
        *files.entry(hash).or_default() += 1;
    }

    let mut referenced = 0u128;
    let mut chunks = BTreeMap::new();
    for (hash, file_count) in files {
        let key = Object {
            kind: Kind::File,
            hash,
        };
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
                    entry.insert(chunk.size);
                }
                Entry::Occupied(entry) => ensure!(
                    *entry.get() == chunk.size,
                    "conflicting raw sizes for chunk {}",
                    chunk.sha256
                ),
            }
        }
    }

    let sizes = store
        .map(|store| store.chunk_sizes(&chunks.keys().copied().collect::<Vec<_>>()))
        .transpose()?;
    let mut raw = 0u128;
    let mut stored = 0u128;
    for (hash, size) in chunks {
        let length = match &sizes {
            Some(sizes) => *sizes
                .get(&hash)
                .with_context(|| format!("missing stored chunk {hash}"))?,
            None => cache
                .size(Object {
                    kind: Kind::Chunk,
                    hash,
                })?
                .with_context(|| {
                    format!(
                        "chunk {hash} is not cached. Try without --offline or run kiste sync first"
                    )
                })?,
        };
        ensure!(
            (2..=size as u64 + 1).contains(&length),
            "unexpected stored size for chunk {hash}"
        );
        raw += size as u128;
        stored += u128::from(length);
    }

    workspace.check_revision()?;
    println!("Referenced files           {}", format_size(referenced));
    println!(
        "Unique raw chunks          {} ({})",
        format_size(raw),
        percent_change(referenced, raw)
    );
    println!(
        "Stored chunks              {} ({})",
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
