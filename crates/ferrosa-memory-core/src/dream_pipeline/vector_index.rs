//! Exact cosine radius join, indexed by disjoint spherical caps. A cache miss
//! always causes additional work, never a missing pair.
use super::*;
use rusqlite::{Connection, params};
use tokio::sync::mpsc;

pub(super) const SCHEMA:&str="
CREATE TABLE vectors(id BLOB PRIMARY KEY,v BLOB,d INTEGER,cap INTEGER,dirty INTEGER,digest BLOB) WITHOUT ROWID;
CREATE INDEX caps ON vectors(d,cap,id);
CREATE INDEX dimensions ON vectors(d,id);";

// If both normalized vectors lie less than (90° - arccos(threshold))/2
// from different signed axes, the triangle inequality precludes a match.
// Bucket zero overlaps every cap. Leave boundaries and zero vectors there.
fn cap(v: &[f32], threshold: f64) -> i64 {
    if !(0.0..=1.).contains(&threshold) || threshold == 0.0 {
        return 0;
    }
    let mut norm = 0.;
    let mut largest = 0.;
    let mut axis = 0;
    for (i, &x) in v.iter().enumerate() {
        let z = f64::from(x);
        norm += z * z;
        if z.abs() > largest {
            largest = z.abs();
            axis = (i as i64 + 1) * if z > 0. { 1 } else { -1 };
        }
    }
    let bound = (1. + (1. - threshold * threshold).sqrt()) / 2.;
    if largest * largest > (bound + 1e-12) * norm {
        axis
    } else {
        0
    }
}

pub(super) fn insert(
    c: &Connection,
    id: Uuid,
    v: Vec<f32>,
    threshold: f64,
    scope: Option<&RunInputs>,
) -> Result<()> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return Ok(());
    }
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    let digest = sha2::Sha256::digest(&bytes);
    let clean = scope.is_some_and(|s| {
        s.prior
            .as_ref()
            .is_some_and(|p| memo::known_digest(s, p, id, &digest))
    });
    let d = v.len() as i64;
    c.prepare_cached("INSERT OR REPLACE INTO vectors VALUES(?,?,?,?,?,?)")?
        .execute(params![
            id,
            bytes,
            d,
            cap(&v, threshold),
            !clean,
            &digest[..]
        ])?;
    Ok(())
}

fn decode(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect()
}
#[derive(Default, Debug)]
pub(super) struct Counts {
    pub dirty: usize,
    pub compared: usize,
    pub matched: usize,
}

pub(super) fn compare(
    c: &Connection,
    tx: &mpsc::Sender<Result<links::Link>>,
    threshold: f64,
) -> Result<Counts> {
    let mut stats = Counts::default();
    let mut outer = c.prepare("SELECT id,v,d,cap FROM vectors WHERE dirty ORDER BY id")?;
    let mut rows = outer.query([])?;
    while let Some(row) = rows.next()? {
        if tx.is_closed() {
            break;
        }
        stats.dirty += 1;
        let id: Uuid = row.get(0)?;
        let left = decode(row.get_ref(1)?.as_blob()?);
        let d: i64 = row.get(2)?;
        let axis: i64 = row.get(3)?;
        let sql = if axis == 0 {
            "SELECT id,v,dirty FROM vectors WHERE d=?1 AND (?2=0) AND (dirty=0 OR id>?3)"
        } else {
            "SELECT id,v,dirty FROM vectors WHERE d=?1 AND cap IN (0,?2) AND (dirty=0 OR id>?3)"
        };
        let mut q = c.prepare_cached(sql)?;
        let mut matches = q.query(params![d, axis, id])?;
        while let Some(r) = matches.next()? {
            let other: Uuid = r.get(0)?;
            if other == id {
                continue;
            }
            let right = decode(r.get_ref(1)?.as_blob()?);
            stats.compared += 1;
            let weight = cosine_similarity(&left, &right);
            if weight >= threshold && weight.is_finite() {
                stats.matched += 1;
                if tx
                    .blocking_send(Ok(links::Link {
                        src: id.min(other),
                        dst: id.max(other),
                        entity: None,
                        weight,
                    }))
                    .is_err()
                {
                    return Ok(stats);
                }
            }
        }
    }
    tracing::info!(?stats, "Dream vector join");
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    fn run(
        vs: &[Vec<f32>],
        threshold: f64,
        changed_after: usize,
    ) -> Result<(Counts, BTreeSet<(usize, usize)>)> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(SCHEMA)?;
        for (i, v) in vs.iter().enumerate() {
            let id = Uuid::from_u128(i as u128);
            insert(&c, id, v.clone(), threshold, None)?;
            if i < changed_after {
                c.execute("UPDATE vectors SET dirty=0 WHERE id=?", [id])?;
            }
        }
        let (tx, mut rx) = mpsc::channel(16384);
        let stats = compare(&c, &tx, threshold)?;
        drop(tx);
        let mut got = BTreeSet::new();
        while let Some(edge) = rx.blocking_recv() {
            let link = edge?;
            assert!(got.insert((link.src.as_u128() as usize, link.dst.as_u128() as usize)));
        }
        Ok((stats, got))
    }
    #[test]
    fn exact_radius_matches_oracle_across_caps_and_revisions() -> Result<()> {
        let vs = vec![
            vec![1., 0.],
            vec![0., 1.],
            vec![-1., 0.],
            vec![0., 0.],
            vec![0.9, 0.4],
            vec![0.8, 0.6],
            vec![-0.9, -0.1],
            vec![0., 0., 1.],
        ];
        for t in [-0.5, 0., 0.35, 0.82, 0.995, 1.] {
            for changed in [0, 3, vs.len()] {
                let (stats, got) = run(&vs, t, changed)?;
                let mut want = BTreeSet::new();
                for (i, v) in vs.iter().enumerate() {
                    for (j, w) in vs.iter().enumerate().skip(i + 1) {
                        if j >= changed && v.len() == w.len() && cosine_similarity(v, w) >= t {
                            want.insert((i, j));
                        }
                    }
                }
                assert_eq!(got, want);
                if changed == vs.len() {
                    assert_eq!(stats.compared, 0);
                }
            }
        }
        Ok(())
    }
    #[test]
    fn separated_caps_need_no_cross_comparisons() -> Result<()> {
        let mut vs: Vec<_> = (0..512)
            .map(|i| {
                let mut v = vec![0.; 512];
                v[i] = 1.;
                v
            })
            .collect();
        vs.push(vs[0].clone());
        let (stats, got) = run(&vs, 0.82, 0)?;
        assert_eq!(stats.compared, 1);
        assert_eq!(got, BTreeSet::from([(0, 512)]));
        Ok(())
    }
}
