//! The nearest names of each name within a cosine radius, indexed by disjoint
//! spherical caps. A cache miss always causes additional work, never a missing
//! pair. The links grow with the names, not with their pairs.
use super::*;
use rusqlite::{Connection, params};
use tokio::sync::mpsc;

pub(super) const SCHEMA:&str="
CREATE TABLE vectors(id BLOB PRIMARY KEY,v BLOB,d INTEGER,cap INTEGER,dirty INTEGER,digest BLOB) WITHOUT ROWID;
CREATE INDEX caps ON vectors(d,cap,id);
CREATE INDEX dimensions ON vectors(d,id);
CREATE TABLE near(id BLOB PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE linked(src BLOB,dst BLOB,PRIMARY KEY(src,dst)) WITHOUT ROWID;";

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

/// A name in the join, with its vector.
struct Name {
    id: Uuid,
    vector: Vec<f32>,
    dimensions: i64,
    cap: i64,
}

impl Name {
    /// From the columns `id,v,d,cap`.
    fn read(row: &rusqlite::Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            vector: decode(row.get_ref(1)?.as_blob()?),
            dimensions: row.get(2)?,
            cap: row.get(3)?,
        })
    }
}

/// Another name that is alike enough, and whether it changed since the last run.
struct Match {
    id: Uuid,
    weight: f64,
    dirty: bool,
}

/// Every name whose vector is at least `threshold` like that of `name`.
fn alike(
    c: &Connection,
    name: &Name,
    threshold: f64,
    stats: &mut Counts,
    mut found: impl FnMut(Match) -> Result<()>,
) -> Result<()> {
    let sql = if name.cap == 0 {
        "SELECT id,v,dirty FROM vectors WHERE d=?1 AND ?2=0 AND id<>?3"
    } else {
        "SELECT id,v,dirty FROM vectors WHERE d=?1 AND cap IN (0,?2) AND id<>?3"
    };
    let mut others = c.prepare_cached(sql)?;
    let mut rows = others.query(params![name.dimensions, name.cap, name.id])?;
    while let Some(row) = rows.next()? {
        stats.compared += 1;
        let weight = cosine_similarity(&name.vector, &decode(row.get_ref(1)?.as_blob()?));
        if weight >= threshold && weight.is_finite() {
            stats.matched += 1;
            found(Match {
                id: row.get(0)?,
                weight,
                dirty: row.get(2)?,
            })?;
        }
    }
    Ok(())
}

/// Keep `new` among the [`links::NEIGHBORS`] best in `best`. Equal weights
/// are ordered by id, so a run picks the same ones again.
fn keep_best(best: &mut Vec<Match>, new: Match) {
    let better = |m: &Match| {
        m.weight.total_cmp(&new.weight).is_gt() || (m.weight == new.weight && m.id < new.id)
    };
    let place = best.partition_point(better);
    best.insert(place, new);
    best.truncate(links::NEIGHBORS as usize);
}

/// Link the pair unless the other end has linked it already. Returns whether
/// anyone still reads the links.
fn link(
    c: &Connection,
    tx: &mpsc::Sender<Result<links::Link>>,
    name: Uuid,
    other: &Match,
) -> Result<bool> {
    let (src, dst) = (name.min(other.id), name.max(other.id));
    let new = c
        .prepare_cached("INSERT OR IGNORE INTO linked VALUES(?,?)")?
        .execute([src, dst])?;
    if new == 0 {
        return Ok(true);
    }
    let link = links::Link {
        src,
        dst,
        entity: None,
        weight: other.weight,
    };
    Ok(tx.blocking_send(Ok(link)).is_ok())
}

/// Link every changed name to the names most like it, and to those that have
/// it among the names most like them.
pub(super) fn compare(
    c: &Connection,
    tx: &mpsc::Sender<Result<links::Link>>,
    threshold: f64,
) -> Result<Counts> {
    let mut stats = Counts::default();
    let mut changed = c.prepare("SELECT id,v,d,cap FROM vectors WHERE dirty ORDER BY id")?;
    let mut rows = changed.query([])?;
    let mut near = c.prepare("INSERT OR IGNORE INTO near VALUES(?)")?;
    while let Some(row) = rows.next()? {
        if tx.is_closed() {
            return Ok(stats);
        }
        stats.dirty += 1;
        let name = Name::read(row)?;
        let mut best = Vec::new();
        alike(c, &name, threshold, &mut stats, |other| {
            if !other.dirty {
                near.execute([other.id])?;
            }
            keep_best(&mut best, other);
            Ok(())
        })?;
        for other in &best {
            if !link(c, tx, name.id, other)? {
                return Ok(stats);
            }
        }
    }
    // An unchanged name can have a changed one among its best now.
    let mut unchanged =
        c.prepare("SELECT id,v,d,cap FROM vectors WHERE id IN (SELECT id FROM near) ORDER BY id")?;
    let mut rows = unchanged.query([])?;
    while let Some(row) = rows.next()? {
        let name = Name::read(row)?;
        let mut best = Vec::new();
        alike(c, &name, threshold, &mut stats, |other| {
            keep_best(&mut best, other);
            Ok(())
        })?;
        for other in best.iter().filter(|other| other.dirty) {
            if !link(c, tx, name.id, other)? {
                return Ok(stats);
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
    /// Every name links to the eight most like it, whichever of them changed.
    #[test]
    fn names_that_are_alike_link_to_the_nearest_only() -> Result<()> {
        // All within the radius, spread over an arc.
        let vs: Vec<Vec<f32>> = (0..100)
            .map(|i| {
                let angle = (i * 37 % 100) as f32 * 0.004;
                vec![angle.cos(), angle.sin()]
            })
            .collect();
        let nearest = |i: usize| {
            let mut others: Vec<usize> = (0..vs.len()).filter(|j| *j != i).collect();
            let weight = |j: &usize| cosine_similarity(&vs[i], &vs[*j]);
            others.sort_by(|a, b| weight(b).total_cmp(&weight(a)).then(a.cmp(b)));
            others.truncate(8);
            others
        };
        for changed in [0, 60, 99, 100] {
            let picks = (0..vs.len()).flat_map(|i| nearest(i).into_iter().map(move |j| (i, j)));
            let want: BTreeSet<_> = picks
                .filter(|(i, j)| *i >= changed || *j >= changed)
                .map(|(i, j)| (i.min(j), i.max(j)))
                .collect();
            let (_, got) = run(&vs, 0.82, changed)?;
            assert_eq!(got, want, "from {changed}");
            assert!(got.len() <= 8 * vs.len());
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
        assert_eq!(stats.compared, 2, "once from each end of the one pair");
        assert_eq!(got, BTreeSet::from([(0, 512)]));
        Ok(())
    }
}
