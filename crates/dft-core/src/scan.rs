//! The same two atoms solved over and over at different separations.
//!
//! This is the one picture in the application that cannot be made out of a
//! calculation that has already been done. A density surface, an orbital, a
//! ladder of levels - all of those are ways of reading one converged result,
//! but "what happens to the levels as the atoms approach" is a different
//! result at every distance, so the only way to draw it is to solve them all.
//! It is affordable because a diatomic in a minimal basis is small: hydrogen
//! from 0.4 to 3.0 Angstrom in 27 points is under half a second, and the
//! textbook asymmetry - the antibonding level rising further than the bonding
//! one falls - is there in the numbers.
//!
//! Two things are decided here rather than left to the caller.
//!
//! * **The spin state is chosen once, at the shortest distance, and held.**
//!   Letting [`crate::driver`] choose at every point makes the curve jump:
//!   a stretched H2 is better described by a triplet than by the closed shell
//!   it dissociates from, so the two halves of one figure would be answers to
//!   two different questions. Short bonds have no such ambiguity, which is why
//!   the choice is made at the short end. This is the same treatment a geometry
//!   optimisation gives the state, and for the same reason: it is not what is
//!   being varied.
//! * **Each point is solved from its own atomic guess**, not from the density
//!   of the point before. A scan is a set of independent answers - moving along
//!   it in the other direction has to give the same curve - and starting each
//!   one afresh is what makes that true. At 27 points it costs nothing worth
//!   saving.
//! * **The charge is the one the atoms were placed with**, at every point.
//! * **A point the ordinary SCF cannot settle is solved once more** with the
//!   driver's persistent settings. A cation with one hole in a pi shell (Cl2+,
//!   HCl+) otherwise oscillates at every separation and the whole curve is a
//!   gap (docs/v7, "V7-0 で入ったもの"); a stretched single bond (Cl2, F2)
//!   brings its sigma* down to the pi* it sits above, and from there the
//!   ordinary SCF swaps electrons between the two and the far end of the curve
//!   is holes (dev-notes, "中性のスキャンの解き直し"). A point that converges the
//!   first time is untouched, so the second try only ever fills a gap.
//!
//! What comes back per point is the total energy and the ladder of levels, with
//! the degenerate ones grouped ([`ScanLevel::count`]). The grouping is not
//! decoration: it is how a diatomic's sigma levels are told from its pi levels,
//! since pi is doubly degenerate and sigma is not, and there is no delta in a
//! minimal basis over H-Ar. The mirror parity that labels a planar molecule's
//! pi system cannot do it here - a diatomic lies in every plane through its
//! axis, and a parity measured against one of them splits a genuinely
//! degenerate pair into +1 and -1 (dev-notes, "v4-0 の実測").
//!
//! There is no clock: `on_point` returning false is how a caller stops a scan,
//! exactly as `on_step` stops a relaxation.

use crate::basis::BasisKind;
use crate::bonding::OrbitalRef;
use crate::driver::{self, DriverOptions, SpinState};
use crate::grid::GridQuality;
use crate::molecule::{Atom, GeometryError, Molecule};
use crate::orbital;
use crate::scf::{self, ScfOptions, ScfResult, System};

/// The integration grid every point of a scan is solved on.
///
/// A single point's grid rather than the optimiser's finer one: nothing here
/// differentiates the energy, and what the figure shows is the shape of a curve
/// over an Angstrom of bond length, which is orders of magnitude above the
/// quadrature noise.
pub const SCAN_GRID: GridQuality = GridQuality::Medium;

/// One rung of one point's ladder.
///
/// The same shape as an [`crate::orbital::OrbitalInfo`] grouped into a
/// degenerate level, minus everything a curve does not need: no index, because
/// a line is drawn by following the n-th level of a symmetry species from point
/// to point rather than by name, and no parity, because for a diatomic there is
/// none to be had.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScanLevel {
    /// Orbital energy in Hartree, which is the height this rung is drawn at.
    pub energy: f64,
    /// Electrons in one of the orbitals on the rung - not in the rung: two or
    /// zero when the calculation holds both spins in one set of orbitals, one
    /// or zero when it is a single spin channel.
    pub occupation: f64,
    /// Orbitals on the rung, which for a diatomic is what says which symmetry
    /// species it is: two for pi, one for sigma.
    pub count: usize,
    /// Which set of orbitals it belongs to, as an index into
    /// [`ScfResult::channels`]: always zero for a closed shell, and zero then
    /// one - alpha then beta - for a molecule with unpaired electrons.
    pub spin: usize,
    /// Mulliken overlap population between the two nuclei, averaged over the
    /// orbitals on the rung and weighted as `orbitalCharacter` weights it (by
    /// the occupation, and by one electron where there is less): positive for
    /// a bonding level, negative for an antibonding one. The average because a
    /// degenerate rung's orbitals are any rotation of one another, and the
    /// average is the part of the answer that does not depend on which.
    pub overlap: f64,
    /// The inversion parity, averaged over the rung for the same reason, for a
    /// homonuclear pair; `None` for two unlike atoms. Where there is one it is
    /// what says bonding or antibonding ([`crate::bonding::inversion_matrix`]),
    /// and it is also what a line is followed by: a gerade and an ungerade
    /// sigma are two symmetry species and may cross.
    pub inversion: Option<f64>,
}

/// One separation, solved.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanPoint {
    /// Distance between the two nuclei, in Bohr.
    pub distance: f64,
    /// Total energy in Hartree.
    pub energy: f64,
    /// Whether the SCF at this distance found a self-consistent density.
    /// A point that did not is still handed over, as everywhere else in this
    /// engine: it is a gap in a curve, not an error.
    pub converged: bool,
    /// The ladder, lowest first, and for an open-shell molecule all of one
    /// spin's rungs and then all of the other's.
    pub levels: Vec<ScanLevel>,
}

/// Solves `z`, carrying `charges` (in the same order), at `points` separations
/// evenly spaced from `from` to `to`, both in Bohr, calling `on_point` with each
/// as it is produced.
///
/// `on_point` returning false stops the scan where it is; the points already
/// handed over stand. Nothing is returned, because everything a caller gets is
/// what it was given point by point - a scan that is stopped half way is a
/// shorter curve rather than a failure.
///
/// A distance too small to be a molecule at all - two nuclei on top of each
/// other - is skipped rather than solved, and so is every distance when the
/// elements are ones the basis does not cover or the charges are ones
/// [`Molecule::with_atom_charges`] refuses. All of those come back as a scan
/// that produced no points.
pub fn distance_scan(
    z: [u8; 2],
    charges: [i32; 2],
    from: f64,
    to: f64,
    points: usize,
    kind: BasisKind,
    on_point: &mut dyn FnMut(ScanPoint) -> bool,
) {
    let distances: Vec<f64> = spacing(from, to, points)
        .into_iter()
        .filter(|&r| diatomic(z, charges, r).is_ok())
        .collect();
    // Where the state is decided: the short end, where a closed shell is
    // unambiguously the answer (see the module note).
    let Some(shortest) = (0..distances.len()).min_by(|&a, &b| distances[a].total_cmp(&distances[b]))
    else {
        return;
    };

    let Some(mut system) = diatomic(z, charges, distances[shortest])
        .ok()
        .and_then(|molecule| System::build(molecule, kind, SCAN_GRID).ok())
    else {
        return;
    };
    // The search runs to the end: it is at most a couple of SCFs on the
    // smallest geometry of the scan, and stopping it early would leave the rest
    // of the curve solved in a state nothing chose.
    let outcome = driver::solve(&mut system, &DriverOptions::default(), &mut || true);
    let state = outcome.state;
    // Choosing the state meant solving this point, so it is already done.
    let mut chosen = Some((system, outcome.result));

    for (index, &distance) in distances.iter().enumerate() {
        let solved = if index == shortest {
            chosen.take()
        } else {
            solve_at(z, charges, distance, state, kind)
        };
        let Some((system, result)) = solved else {
            continue;
        };
        if !on_point(describe(distance, &system, &result)) {
            return;
        }
    }
}

/// The separations, in the order they are solved and reported.
///
/// A single point is the `from` end rather than the middle or an error: asking
/// for one distance is asking for that distance.
fn spacing(from: f64, to: f64, points: usize) -> Vec<f64> {
    match points {
        0 => Vec::new(),
        1 => vec![from],
        _ => (0..points)
            .map(|i| from + (to - from) * i as f64 / (points - 1) as f64)
            .collect(),
    }
}

/// The two nuclei on the z axis, `distance` Bohr apart, with their charges.
fn diatomic(z: [u8; 2], charges: [i32; 2], distance: f64) -> Result<Molecule, GeometryError> {
    Molecule::new(vec![
        Atom { z: z[0], pos: [0.0, 0.0, 0.0] },
        Atom { z: z[1], pos: [0.0, 0.0, distance] },
    ])?
    .with_atom_charges(charges.to_vec())
}

/// Builds and solves one separation in the state the scan settled on, or `None`
/// when there is no molecule there to solve.
fn solve_at(
    z: [u8; 2],
    charges: [i32; 2],
    distance: f64,
    state: SpinState,
    kind: BasisKind,
) -> Option<(System, ScfResult)> {
    let mut molecule = diatomic(z, charges, distance).ok()?;
    debug_assert_eq!(molecule.charge, state.charge, "the driver keeps the charge");
    molecule.multiplicity = state.multiplicity;
    molecule.validate().ok()?;
    let system = System::build(molecule, kind, SCAN_GRID).ok()?;
    let run = |options: &ScfOptions| {
        if state.is_restricted() {
            scf::run_restricted(&system, options)
        } else {
            scf::run_unrestricted(&system, options)
        }
    };
    let mut result = run(&ScfOptions::default());
    if !result.converged {
        result = run(&DriverOptions::default().persistent_scf);
    }
    Some((system, result))
}

/// One solved separation as the curve wants it: the energy, and the levels with
/// the degenerate ones gathered up.
fn describe(distance: f64, system: &System, result: &ScfResult) -> ScanPoint {
    let mut levels = Vec::new();
    for (spin, set) in orbital::list(system, result).iter().enumerate() {
        for group in orbital::degenerate_groups(set) {
            let head = set[group.start];
            let count = group.len();
            let overlap = group
                .clone()
                .map(|k| {
                    let at = OrbitalRef { channel: spin, index: set[k].index };
                    let occupation = set[k].occupation.max(1.0);
                    orbital::overlap_population(system, result, at, occupation, 0, 1)
                })
                .sum::<f64>()
                / count as f64;
            let inversion = set[group.clone()]
                .iter()
                .map(|info| info.inversion)
                .sum::<Option<f64>>()
                .map(|sum| sum / count as f64);
            levels.push(ScanLevel {
                energy: head.energy,
                occupation: head.occupation,
                count,
                spin,
                overlap,
                inversion,
            });
        }
    }
    ScanPoint { distance, energy: result.energy, converged: result.converged, levels }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::BOHR_PER_ANGSTROM;
    use crate::scf::OCCUPIED_THRESHOLD;

    /// Scans in the unit the figures are labelled in, which is also the unit the
    /// measured table in `docs/v4/V4-7.md` is written in.
    fn scan(z: [u8; 2], from: f64, to: f64, points: usize) -> Vec<ScanPoint> {
        let mut collected = Vec::new();
        distance_scan(
            z,
            [0, 0],
            from * BOHR_PER_ANGSTROM,
            to * BOHR_PER_ANGSTROM,
            points,
            BasisKind::Sto3g,
            &mut |point| {
                collected.push(point);
                true
            },
        );
        collected
    }

    fn occupied(level: &ScanLevel) -> bool {
        level.occupation > OCCUPIED_THRESHOLD
    }

    /// The point of the whole figure, and the one the measured table covers:
    /// two hydrogens far apart have two levels at the same height, and bringing
    /// them together splits those into a bonding and an antibonding one.
    #[test]
    fn hydrogen_splits_one_level_into_a_bonding_and_an_antibonding_one() {
        let points = scan([1, 1], 0.4, 3.0, 27);
        assert_eq!(points.len(), 27);
        assert!(points.iter().all(|point| point.converged), "every separation has to solve");

        // Two orbitals in a minimal basis, neither of them degenerate: sigma
        // and sigma*, and nothing here is a pi.
        for point in &points {
            assert_eq!(point.levels.len(), 2, "at {} Bohr", point.distance);
            assert!(point.levels.iter().all(|level| level.count == 1));
        }

        // The state did not change hands along the way. A triplet is solved
        // with the two spins in separate sets of orbitals, which would show up
        // as a second channel and as one electron per orbital instead of two;
        // the closed shell the scan started from has neither.
        assert!(points.iter().all(|point| point.levels.iter().all(|level| level.spin == 0)));
        assert!(points
            .iter()
            .all(|point| point.levels.iter().filter(|level| occupied(level)).count() == 1));
        assert!(points.iter().all(|point| point.levels[0].occupation == 2.0));

        // Which is which, by symmetry and by where the electrons sit, and the two
        // agree: gerade and piling up between the nuclei, then ungerade and
        // pulling out from between them.
        for point in &points {
            let [lower, upper] = [point.levels[0], point.levels[1]];
            assert!(lower.inversion.is_some_and(|parity| parity > 0.999), "{lower:?}");
            assert!(upper.inversion.is_some_and(|parity| parity < -0.999), "{upper:?}");
            assert!(lower.overlap > 0.0 && upper.overlap < 0.0, "at {} Bohr", point.distance);
        }

        let bonding: Vec<f64> = points.iter().map(|point| point.levels[0].energy).collect();
        let antibonding: Vec<f64> = points.iter().map(|point| point.levels[1].energy).collect();

        // Close in, a gap of well over a Hartree; far out, the two levels have
        // come back together. Both figures are from the table in the ticket,
        // loosely: the measured gaps are 1.34 and 0.019 Hartree.
        assert!(antibonding[0] - bonding[0] > 1.3, "at 0.4 A: {}", antibonding[0] - bonding[0]);
        let last = points.len() - 1;
        assert!(
            antibonding[last] - bonding[last] < 0.03,
            "at 3.0 A: {}",
            antibonding[last] - bonding[last]
        );

        // And they close monotonically: pulling the atoms apart raises the
        // bonding level and lowers the antibonding one at every step.
        for i in 1..points.len() {
            assert!(bonding[i] > bonding[i - 1], "bonding level fell at point {i}");
            assert!(antibonding[i] < antibonding[i - 1], "antibonding level rose at point {i}");
        }
    }

    /// A caller stops a scan by saying so, which is the only way it can be
    /// stopped: there is no clock in here.
    #[test]
    fn a_caller_that_has_seen_enough_stops_the_scan() {
        let mut collected = Vec::new();
        distance_scan(
            [1, 1],
            [0, 0],
            0.6 * BOHR_PER_ANGSTROM,
            2.0 * BOHR_PER_ANGSTROM,
            20,
            BasisKind::Sto3g,
            &mut |point| {
                collected.push(point);
                collected.len() < 3
            },
        );
        assert_eq!(collected.len(), 3);
        // The three that did arrive are ordinary points, in order.
        assert!(collected.iter().all(|point| point.converged));
        assert!(collected[0].distance < collected[1].distance);
        assert!(collected[1].distance < collected[2].distance);
    }

    /// Nitrogen is the case that makes `count` a label rather than a number:
    /// its bonding pi pair and its empty pi* pair are degenerate, and its sigma
    /// levels are not.
    #[test]
    fn nitrogen_has_a_degenerate_level_full_and_another_empty() {
        let points = scan([7, 7], 1.0, 1.2, 3);
        let bottom = points
            .iter()
            .min_by(|a, b| a.energy.total_cmp(&b.energy))
            .expect("three points were asked for");
        assert!(bottom.converged);

        let degenerate = |full: bool| {
            bottom.levels.iter().filter(|level| level.count == 2 && occupied(level) == full).count()
        };
        assert_eq!(degenerate(true), 1, "the pi pair holding the second and third bonds");
        assert_eq!(degenerate(false), 1, "the pi* pair above it");
        // Every other level is a sigma, which is not degenerate with anything.
        assert!(bottom.levels.iter().all(|level| level.count <= 2));
        // Fourteen electrons, all in one set of orbitals.
        assert!(bottom.levels.iter().all(|level| level.spin == 0));
        let electrons: f64 =
            bottom.levels.iter().map(|level| level.count as f64 * level.occupation).sum();
        assert_eq!(electrons, 14.0);
    }

    /// Oxygen, which is why a scan has to be able to carry two spins at once:
    /// its two highest electrons sit one in each of a degenerate pair of pi*
    /// orbitals, with the same spin, and the matching rung of the other spin is
    /// empty.
    #[test]
    fn oxygen_keeps_its_two_spins_apart_with_one_pi_star_rung_half_filled() {
        let points = scan([8, 8], 1.1, 1.3, 3);
        let bottom = points
            .iter()
            .min_by(|a, b| a.energy.total_cmp(&b.energy))
            .expect("three points were asked for");
        assert!(bottom.converged);

        let ladder = |spin: usize| -> Vec<ScanLevel> {
            bottom.levels.iter().copied().filter(|level| level.spin == spin).collect()
        };
        let (up, down) = (ladder(0), ladder(1));
        assert!(!down.is_empty(), "the two spins have to be solved separately");
        assert!(bottom.levels.iter().all(|level| level.spin < 2));

        let electrons = |rungs: &[ScanLevel]| -> f64 {
            rungs.iter().map(|level| level.count as f64 * level.occupation).sum()
        };
        assert_eq!(electrons(&up), 9.0);
        assert_eq!(electrons(&down), 7.0);

        // The highest rung holding electrons in the fuller spin is the pi*
        // pair. It is not the top of that ladder - the empty sigma* is above it
        // (dev-notes, "V4-3 の実装メモ") - so it is found by looking for the
        // last occupied rung rather than by counting down from the end.
        let highest = up.iter().rposition(occupied).expect("nine electrons are in something");
        assert_eq!(up[highest].count, 2, "the two unpaired electrons share one rung");
        assert_eq!(up[highest].occupation, 1.0, "one electron each, not a pair");

        // And the same rung of the other spin is empty, which is the whole of
        // what makes oxygen a triplet. The two ladders have the same rungs in
        // the same places here, so the rung at the same position is the same
        // orbitals; `partner` on the static ladder says so too, pairing the two
        // (dev-notes, "V4-3 の実装メモ").
        assert_eq!(down.len(), up.len());
        assert_eq!(down[highest].count, 2);
        assert!(!occupied(&down[highest]), "the down pi* has to be empty");

        // And it is a pi*: gerade, which for a pi is antibonding, in both spins.
        for rung in [up[highest], down[highest]] {
            assert!(rung.inversion.is_some_and(|parity| parity > 0.999), "{rung:?}");
            assert!(rung.overlap < 0.0, "{rung:?}");
        }
        // Nothing below it in that ladder is empty: it is the lowest empty rung
        // of the spin that has fewer electrons.
        assert_eq!(down.iter().position(|level| !occupied(level)), Some(highest));
    }

    /// The degenerate cases of the spacing, which no figure asks for but a
    /// caller can.
    /// Two unlike atoms have no inversion, so their rungs carry none; what names
    /// them is the overlap population, and hydrogen fluoride's lone pairs have
    /// nothing between the nuclei.
    #[test]
    fn hydrogen_fluoride_has_no_inversion_and_nonbonding_lone_pairs() {
        let points = scan([1, 9], 0.9, 1.0, 2);
        for point in &points {
            assert!(point.levels.iter().all(|level| level.inversion.is_none()));
            let pi = point.levels.iter().find(|level| level.count == 2).expect("a pi pair");
            assert!(pi.overlap.abs() < 1e-3, "{pi:?}");
            let top = point.levels.last().unwrap();
            assert!(top.overlap < -0.5, "the empty sigma* is antibonding: {top:?}");
        }
    }

    /// Electrons on a rung times the orbitals on it, summed over the ladder.
    fn electrons(point: &ScanPoint) -> f64 {
        point.levels.iter().map(|level| level.count as f64 * level.occupation).sum()
    }

    fn charged_scan(
        z: [u8; 2],
        charges: [i32; 2],
        from: f64,
        to: f64,
        points: usize,
    ) -> Vec<ScanPoint> {
        let mut collected = Vec::new();
        distance_scan(
            z,
            charges,
            from * BOHR_PER_ANGSTROM,
            to * BOHR_PER_ANGSTROM,
            points,
            BasisKind::Sto3g,
            &mut |point| {
                collected.push(point);
                true
            },
        );
        collected
    }

    /// The charge is the one placed, at every point, and which of the two atoms
    /// carries it makes no difference to the SCF: H2+ is one electron whichever
    /// proton is bare.
    #[test]
    fn a_charged_scan_keeps_its_charge_wherever_it_was_placed() {
        let left = charged_scan([1, 1], [1, 0], 0.6, 2.4, 7);
        let right = charged_scan([1, 1], [0, 1], 0.6, 2.4, 7);
        assert_eq!(left.len(), 7);
        for (a, b) in left.iter().zip(&right) {
            assert!(a.converged, "at {} Bohr", a.distance);
            assert_eq!(electrons(a), 1.0, "at {} Bohr", a.distance);
            // One electron is a doublet, solved as two spin channels.
            assert!(a.levels.iter().any(|level| level.spin == 1));
            assert!((a.energy - b.energy).abs() < 1e-10, "at {} Bohr", a.distance);
        }
        // Neither ends up bound to the neutral molecule's energy: at the same
        // separations H2 has an electron more and lies well below.
        let neutral = scan([1, 1], 0.6, 2.4, 7);
        for (ion, molecule) in left.iter().zip(&neutral) {
            assert_eq!(electrons(molecule), 2.0);
            assert!(ion.energy > molecule.energy, "at {} Bohr", ion.distance);
        }
    }

    /// Cl2+ has one hole in a pi pair, and the ordinary SCF swaps the hole back
    /// and forth between the two orbitals at every separation - the whole curve
    /// would be a gap. The second, persistent try is what closes it, over the
    /// range a charged scan is drawn on (up to 1.4 times the bond length, 2.08
    /// Angstrom for this molecule in this basis; docs/v7, "V7-0 で入ったもの").
    #[test]
    fn a_cation_with_a_hole_in_a_pi_pair_is_solved_at_every_separation() {
        let bond = 2.08;
        let points = charged_scan([17, 17], [1, 0], 0.7 * bond, 1.4 * bond, 6);
        assert_eq!(points.len(), 6);
        for point in &points {
            assert!(point.converged, "at {} Bohr", point.distance);
            assert_eq!(electrons(point), 33.0, "at {} Bohr", point.distance);
        }

        // And it really is the second try: the ordinary one fails there.
        let molecule = diatomic([17, 17], [1, 0], bond * BOHR_PER_ANGSTROM).unwrap();
        let system = System::build(molecule, BasisKind::Sto3g, SCAN_GRID).unwrap();
        let plain = scf::run_unrestricted(&system, &ScfOptions::default());
        assert!(!plain.converged, "Cl2+ converged unaided; this no longer tests the retry");
    }

    /// The same second try for a neutral pair. Hydrogen fluoride held as a
    /// closed shell loses the ordinary SCF from 1.89 Angstrom out, which was the
    /// far end of its curve as holes; now it is not (dev-notes, "中性のスキャンの
    /// 解き直し").
    #[test]
    fn a_stretched_neutral_bond_is_solved_past_where_the_ordinary_scf_gives_up() {
        // From the bond, as the figure walks it, since the short end is where
        // the state is chosen: 0.95, 1.2, ... 1.95, 2.2 Angstrom.
        let points = scan([1, 9], 0.95, 2.2, 6);
        assert_eq!(points.len(), 6);
        for point in &points {
            assert!(point.converged, "at {} Bohr", point.distance);
            assert!(point.levels.iter().all(|level| level.spin == 0), "still the closed shell");
        }
        // Pulling further still costs energy past the bottom of the well, on
        // both sides of 1.89: the retry has not landed on something that falls
        // away.
        assert!(points[1..].windows(2).all(|pair| pair[1].energy > pair[0].energy));

        let molecule = diatomic([1, 9], [0, 0], 2.2 * BOHR_PER_ANGSTROM).unwrap();
        let system = System::build(molecule, BasisKind::Sto3g, SCAN_GRID).unwrap();
        let plain = scf::run_restricted(&system, &ScfOptions::default());
        assert!(!plain.converged, "HF converged unaided; this no longer tests the retry");
    }

    #[test]
    fn asking_for_one_distance_or_none_is_answered_literally() {
        let one = scan([1, 1], 0.74, 3.0, 1);
        assert_eq!(one.len(), 1);
        assert!((one[0].distance - 0.74 * BOHR_PER_ANGSTROM).abs() < 1e-12);

        assert!(scan([1, 1], 0.4, 3.0, 0).is_empty());
        // Two nuclei on top of each other are not a molecule, so there is
        // nothing to solve and nothing comes back.
        assert!(scan([1, 1], 0.0, 0.0, 1).is_empty());
        // Nor is an element the tables do not cover.
        assert!(scan([1, 30], 0.4, 3.0, 5).is_empty());
    }

}
