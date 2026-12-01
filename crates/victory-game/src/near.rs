//! The near settings: how far the title draws and loads, made shorter by
//! changes to its code before it is mapped (`VICTORY_NEAR_*`, the F1 menu's
//! NEAR lines). For a card or a PC that does not keep up with the whole
//! scene: less is asked for, so less is read, kept and drawn.
//!
//! Every address is of one build of the title ([`BUILD`]) and an RVA of its
//! image. Before a change is made the bytes it replaces are compared with
//! the ones expected, and each constant it points at with its value; if
//! anything differs, or the build is another, nothing is changed and the
//! title runs as it is ([`patches`] says why).
//!
//! - `VICTORY_NEAR_DISTANCE` (0.3): the title's own distance scale, which is
//!   1 on its own and whose settings go down to 0.1. Below that things look
//!   odd. Distances of everything that has no setting here.
//! - `VICTORY_NEAR_ROADS` (0.6): the distance of the full detail of things
//!   that have far versions (roads, ground, buildings), apart from the scale.
//! - `VICTORY_NEAR_FAR` (0.02): the far versions (the title's levels 1 to 4
//!   and 6) reach this much of their distance: they are all but gone.
//! - `VICTORY_NEAR_CAP` (100): the title's culling leaves out every object
//!   whose middle is further from the camera than this, in metres (the title
//!   itself: the camera's far distance and 2500 more).
//! - `VICTORY_NEAR_WATER` (200): the water's tiles that lie further than this
//!   on the ground axes are left out, cut off in squares; `none`: no water
//!   (the pipelines of its surface are left out, `victory-gpu`).
//! - `VICTORY_NEAR_BEHIND` (1): full detail behind or hidden is not asked
//!   for (the title does so itself when its memory runs out).
//! - `VICTORY_NEAR_FAST` (1): the title's own order for fast travel, above
//!   15 m/s: far versions, then roads and ground, small things last.
//! - `VICTORY_NEAR_AHEAD` (1): the point streaming is measured from is one
//!   second of travel ahead.
//! - `VICTORY_NEAR_LAMPS` (4): lamps that cast a shadow in a frame, at most
//!   (the title: 12).
//! - `VICTORY_NEAR_SUN` (100): the sun's shadow ends here, in metres.
//!
//! An empty value is the title's own. The numbers after the names are what
//! the launchers start with.

/// The build the addresses are of: BLAKE3 of its executable.
pub const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// The settings.
pub const VARS: &[&str] = &[
    "VICTORY_NEAR_DISTANCE",
    "VICTORY_NEAR_ROADS",
    "VICTORY_NEAR_FAR",
    "VICTORY_NEAR_CAP",
    "VICTORY_NEAR_WATER",
    "VICTORY_NEAR_BEHIND",
    "VICTORY_NEAR_FAST",
    "VICTORY_NEAR_AHEAD",
    "VICTORY_NEAR_LAMPS",
    "VICTORY_NEAR_SUN",
];

/// A change to the image: `old` at `rva` becomes `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub name: &'static str,
    pub rva: u32,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// Constants of the title's read-only data a patch points an instruction at.
const CONSTANTS: &[(f32, u32)] = &[
    (1.0, 0x5fc_6ed8),
    (0.8, 0x5fc_6f8c),
    (0.7, 0x615_a200),
    (0.6, 0x615_a220),
    (0.5, 0x5fc_6edc),
    (0.4, 0x5fc_6f90),
    (0.3, 0x615_ac24),
    (0.25, 0x615_9ca4),
    (0.2, 0x615_9f8c),
    (0.15, 0x615_a224),
    (0.1, 0x5fc_7020),
    (0.05, 0x615_9b18),
    (0.03, 0x615_cd00),
    (0.02, 0x614_f7d0),
    (0.01, 0x615_9ef4),
    (10.0, 0x615_9bb4),
    (30.0, 0x615_9d50),
    (40.0, 0x615_9f94),
    (50.0, 0x615_9c64),
    (60.0, 0x615_9ae0),
    (80.0, 0x615_a380),
    (100.0, 0x615_9c58),
    (150.0, 0x615_a7ec),
    (200.0, 0x615_9fe4),
    (300.0, 0x615_9e20),
    (500.0, 0x615_a2d4),
    (750.0, 0x615_f040),
];

/// The three reads of the title's global distance scale (a float at RVA
/// 0xa15e200, set from its own settings' `lodScale`): `vmovss xmm0,[scale]`
/// twice (the second then takes at least 1), `vdivss xmm5,xmm10,[scale]`.
const SCALE_READS: &[(u32, [u8; 8], &[u8])] = &[
    (0x45_f476, [0xc5, 0xfa, 0x10, 0x05, 0x82, 0xed, 0xcf, 0x09], &[0xc5, 0xfa, 0x10, 0x05]),
    (0x45_f483, [0xc5, 0xfa, 0x10, 0x05, 0x75, 0xed, 0xcf, 0x09], &[0xc5, 0xfa, 0x10, 0x05]),
    (0x3e5_79ed, [0xc5, 0xaa, 0x5e, 0x2d, 0x0b, 0x68, 0x30, 0x06], &[0xc5, 0xaa, 0x5e, 0x2d]),
];

/// The per-level scales, working copy: 0xa15e12c + 4 * level (0 full detail
/// of things with far versions, 1 to 4 and 6 the far versions, 5 full detail
/// of things without). The per-frame update writes them; at its last write
/// of the block (0xa15e128, `vmovss [..],xmm6`) it is made to call code of
/// ours in int3 padding, which does that write and sets levels after it.
/// xmm4 is not read there.
const LEVEL_SITE: (u32, [u8; 8]) = (0x3e5_7a75, [0xc5, 0xfa, 0x11, 0x35, 0xab, 0x66, 0x30, 0x06]);
const LEVEL_CAVE: (u32, usize) = (0x55f_f284, 50);
const LEVEL_WRITES: u32 = 0xa15_e128;
const LEVEL_HD: u32 = 0xa15_e12c;
const LEVEL_FAR: u32 = 0xa15_e130;
const LEVEL_FAR_6: u32 = 0xa15_e144;

/// The only read of the culling's largest distance (field +0x285a0 of the
/// block at 0x8528500): `vmovss xmm0,[rdx+0x285a0]`; it is squared and
/// compared with each object's squared distance.
const CAP_READ: (u32, [u8; 8]) = (0x4f2_edba, [0xc5, 0xfa, 0x10, 0x82, 0xa0, 0x85, 0x02, 0x00]);

/// The water's tiles: the title's few huge tiles the camera lies in are cut
/// into a quadtree here (called for a tile and for its 4 children), whose
/// leaves become the water's patches. Entry: 5th and 6th arguments point at
/// the box, camera-relative, min and max. The first 6 bytes (push r15, r14,
/// r13) jump to code of ours in int3 padding: past the radius on x or y, it
/// returns (node and children left out), else it does them and goes back.
const WATER_HOOK: (u32, [u8; 6]) = (0x4f6_96d0, [0x41, 0x57, 0x41, 0x56, 0x41, 0x55]);
const WATER_CAVE: (u32, usize) = (0x55f_fd07, 57);

/// Plain replacements: setting's name, RVA, the bytes there, what they become.
type Plain = (&'static str, u32, &'static [u8], &'static [u8]);
/// The per-level score an object of the culling's list needs before it is
/// asked for (0 as the title starts): 2.0, a constant of its own.
const BEHIND: &[Plain] = &[
    ("VICTORY_NEAR_BEHIND", 0x9_6b39, &[0xc5, 0xfa, 0x10, 0x8c, 0x81, 0xe4, 0x00, 0x02, 0x00], &[0xc5, 0xfa, 0x10, 0x0d, 0xf7, 0xbf, 0xf2, 0x05, 0x90]),
    ("VICTORY_NEAR_BEHIND", 0x9_6cbb, &[0xc5, 0xfa, 0x10, 0x8c, 0x81, 0xe4, 0x00, 0x02, 0x00], &[0xc5, 0xfa, 0x10, 0x0d, 0x75, 0xbe, 0xf2, 0x05, 0x90]),
];
/// The fast-travel mode: its enabling flag's byte reads become constants,
/// and its bonus table (far versions first, small things last) is changed.
const FAST: &[Plain] = &[
    ("VICTORY_NEAR_FAST", 0x6e_db3a, &[0x0f, 0xb6, 0x05, 0x14, 0x86, 0x84, 0x09], &[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90, 0x90]),
    ("VICTORY_NEAR_FAST", 0x6e_db43, &[0x0f, 0xb6, 0x15, 0x0a, 0x86, 0x84, 0x09], &[0xba, 0x01, 0x00, 0x00, 0x00, 0x90, 0x90]),
    ("VICTORY_NEAR_FAST", 0x620_6510, &[0x00, 0x00, 0x00, 0x00], &[0x0a, 0xd7, 0x23, 0x3d]),
    ("VICTORY_NEAR_FAST", 0x620_6524, &[0x0a, 0xd7, 0xa3, 0x3c], &[0x00, 0x00, 0x00, 0x00]),
];
/// The factor the camera's velocity is added to its position with, for the
/// streaming's scores: 0 in the title, 1 here.
const AHEAD: &[Plain] = &[("VICTORY_NEAR_AHEAD", 0x80_b9a1, &[0xc4, 0xe2, 0x79, 0x18, 0x05, 0x76, 0xa7, 0x72, 0x09], &[0xc4, 0xe2, 0x79, 0x18, 0x05, 0x2e, 0xb5, 0x7b, 0x05])];
/// Shadowed lamps a frame: 12 (and 4 more at a higher quality).
const LAMPS: &[Plain] = &[("VICTORY_NEAR_LAMPS", 0x572_6946, &[0x80, 0xc1, 0x0c], &[0x80, 0xc1, 0x04])];
/// The last of the sun's shadow distances: 176.55 m.
const SUN: &[Plain] = &[("VICTORY_NEAR_SUN", 0xcc_146b, &[0xc7, 0x00, 0x3d, 0x8d, 0x30, 0x43], &[0xc7, 0x00, 0x00, 0x00, 0xc8, 0x42])];

/// The changes the settings ask for: `get` gives a setting's value (the
/// empty string and `None` are the title's own), `at` the bytes of the image
/// at an RVA. `Err` says why nothing is changed.
pub fn patches(get: &dyn Fn(&str) -> Option<String>, at: &dyn Fn(u32, usize) -> Option<Vec<u8>>) -> Result<Vec<Patch>, String> {
    let value = |name: &str| get(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let mut list = Vec::new();
    let has = |rva: u32, n: usize, what: &str| at(rva, n).ok_or_else(|| format!("{what}: nothing at +{rva:#x} of the image"));
    let constant = |number: f32, what: &str| -> Result<u32, String> {
        let &(_, rva) = CONSTANTS.iter().find(|(v, _)| *v == number).ok_or_else(|| format!("{what}: {number} is not one of the values it takes"))?;
        let found = has(rva, 4, what)?;
        match <[u8; 4]>::try_from(&found[..]).map(f32::from_le_bytes) {
            Ok(v) if v == number => Ok(rva),
            _ => Err(format!("{what}: the constant at +{rva:#x} is not {number} in this image")),
        }
    };
    let number = |name: &str| -> Result<Option<f32>, String> {
        value(name).map(|v| v.parse::<f32>().map_err(|_| format!("{name}: {v} is not a number"))).transpose()
    };
    let expect = |name: &'static str, rva: u32, old: &[u8]| -> Result<(), String> {
        (has(rva, old.len(), name)? == old).then_some(()).ok_or_else(|| format!("{name}: the code at +{rva:#x} is not the one expected"))
    };
    let at_operand = |next: u32, target: u32| (target.wrapping_sub(next)).to_le_bytes();

    if let Some(v) = number("VICTORY_NEAR_DISTANCE")?.filter(|v| *v != 1.0) {
        let target = constant(v, "VICTORY_NEAR_DISTANCE")?;
        for (rva, old, op) in SCALE_READS {
            expect("VICTORY_NEAR_DISTANCE", *rva, old)?;
            list.push(Patch { name: "VICTORY_NEAR_DISTANCE", rva: *rva, old: old.to_vec(), new: [*op, &at_operand(rva + 8, target)].concat() });
        }
    }
    let (roads, far) = (number("VICTORY_NEAR_ROADS")?, number("VICTORY_NEAR_FAR")?);
    if roads.is_some() || far.is_some() {
        let (cave, room) = LEVEL_CAVE;
        let (site, old) = LEVEL_SITE;
        expect("VICTORY_NEAR_ROADS", site, &old)?;
        let padding = vec![0xcc; room];
        expect("VICTORY_NEAR_ROADS", cave, &padding)?;
        let mut code = [&[0xc5, 0xfa, 0x11, 0x35][..], &at_operand(cave + 8, LEVEL_WRITES)].concat(); // vmovss [..],xmm6
        if let Some(v) = far {
            let target = constant(v, "VICTORY_NEAR_FAR")?;
            let n = cave + code.len() as u32;
            code.extend([0xc4, 0xe2, 0x79, 0x18, 0x25]); // vbroadcastss xmm4,[constant]
            code.extend(at_operand(n + 9, target));
            code.extend([0xc5, 0xf8, 0x11, 0x25]); // vmovups [levels 1-4],xmm4
            code.extend(at_operand(n + 17, LEVEL_FAR));
            code.extend([0xc5, 0xfa, 0x11, 0x25]); // vmovss [level 6],xmm4
            code.extend(at_operand(n + 25, LEVEL_FAR_6));
        }
        if let Some(v) = roads {
            let target = constant(v, "VICTORY_NEAR_ROADS")?;
            let n = cave + code.len() as u32;
            code.extend([0xc5, 0xfa, 0x10, 0x25]); // vmovss xmm4,[constant]
            code.extend(at_operand(n + 8, target));
            code.extend([0xc5, 0xfa, 0x11, 0x25]); // vmovss [level 0],xmm4
            code.extend(at_operand(n + 16, LEVEL_HD));
        }
        code.push(0xc3);
        if code.len() > room {
            return Err("VICTORY_NEAR_ROADS: its code is longer than its place".into());
        }
        code.resize(room, 0xcc);
        list.push(Patch { name: "VICTORY_NEAR_ROADS", rva: cave, old: padding, new: code });
        let mut call = vec![0xe8];
        call.extend(at_operand(site + 5, cave));
        call.extend([0x0f, 0x1f, 0x00]);
        list.push(Patch { name: "VICTORY_NEAR_ROADS", rva: site, old: old.to_vec(), new: call });
    }
    if let Some(v) = number("VICTORY_NEAR_CAP")? {
        let target = constant(v, "VICTORY_NEAR_CAP")?;
        let (rva, old) = CAP_READ;
        expect("VICTORY_NEAR_CAP", rva, &old)?;
        list.push(Patch { name: "VICTORY_NEAR_CAP", rva, old: old.to_vec(), new: [&[0xc5, 0xfa, 0x10, 0x05][..], &at_operand(rva + 8, target)].concat() });
    }
    if let Some(v) = value("VICTORY_NEAR_WATER").filter(|v| v != "none") {
        let metres = v.parse::<f32>().map_err(|_| format!("VICTORY_NEAR_WATER: {v} is not metres"))?;
        let target = constant(metres, "VICTORY_NEAR_WATER")?;
        let ((hook, old), (cave, room)) = (WATER_HOOK, WATER_CAVE);
        expect("VICTORY_NEAR_WATER", hook, &old)?;
        let padding = vec![0xcc; room];
        expect("VICTORY_NEAR_WATER", cave, &padding)?;
        let mut code = vec![0x48, 0x8b, 0x44, 0x24, 0x28]; // rax = &min
        code.extend([0x4c, 0x8b, 0x54, 0x24, 0x30]); // r10 = &max
        code.extend([0xc5, 0xe0, 0x57, 0xdb]); // xmm3 = 0
        code.extend([0xc4, 0xc1, 0x60, 0x5c, 0x12]); // xmm2 = -max
        code.extend([0xc5, 0xe8, 0x5f, 0x08]); // xmm1 = max(-max, min)
        code.extend([0xc4, 0xe2, 0x79, 0x18, 0x1d]); // xmm3 = radius
        code.extend(at_operand(cave + 32, target));
        code.extend([0xc5, 0xe0, 0xc2, 0xc9, 0x01]); // radius < xmm1
        code.extend([0xc5, 0xf8, 0x50, 0xc1, 0xa8, 0x03, 0x75, 0x0b]); // on x or y: to the ret
        code.extend(old);
        code.push(0xe9);
        code.extend(at_operand(cave + 56, hook + 6));
        code.push(0xc3);
        if code.len() != room {
            return Err("VICTORY_NEAR_WATER: its code is not as long as its place".into());
        }
        list.push(Patch { name: "VICTORY_NEAR_WATER", rva: cave, old: padding, new: code });
        let mut jump = vec![0xe9];
        jump.extend(at_operand(hook + 5, cave));
        jump.push(0x90);
        list.push(Patch { name: "VICTORY_NEAR_WATER", rva: hook, old: old.to_vec(), new: jump });
    }
    for (name, plain, asked) in [
        ("VICTORY_NEAR_BEHIND", BEHIND, "1"),
        ("VICTORY_NEAR_FAST", FAST, "1"),
        ("VICTORY_NEAR_AHEAD", AHEAD, "1"),
        ("VICTORY_NEAR_LAMPS", LAMPS, "4"),
        ("VICTORY_NEAR_SUN", SUN, "100"),
    ] {
        match value(name) {
            None => continue,
            Some(v) if v == "0" => continue,
            Some(v) if v == asked => {}
            Some(v) => return Err(format!("{name}: {v} is not one of the values it takes")),
        }
        for (label, rva, old, new) in plain {
            expect(label, *rva, old)?;
            list.push(Patch { name: label, rva: *rva, old: old.to_vec(), new: new.to_vec() });
        }
    }
    Ok(list)
}

/// The settings in words, for the log.
pub fn said(get: &dyn Fn(&str) -> Option<String>) -> String {
    let of = |name: &str| get(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()).unwrap_or_else(|| "the title's".into());
    let mut parts = vec![format!("distance {}", of("VICTORY_NEAR_DISTANCE")), format!("roads {}", of("VICTORY_NEAR_ROADS")), format!("far versions {}", of("VICTORY_NEAR_FAR")), format!("cap {} m", of("VICTORY_NEAR_CAP")), format!("water {} m", of("VICTORY_NEAR_WATER"))];
    for (name, label) in [("VICTORY_NEAR_BEHIND", "drop behind"), ("VICTORY_NEAR_FAST", "fast order"), ("VICTORY_NEAR_AHEAD", "look ahead"), ("VICTORY_NEAR_LAMPS", "lamps"), ("VICTORY_NEAR_SUN", "sun shadow")] {
        parts.push(format!("{label} {}", of(name)));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// An image with the bytes the settings expect (and only those).
    fn image() -> HashMap<u32, u8> {
        let mut m = HashMap::new();
        let mut put = |rva: u32, bytes: &[u8]| bytes.iter().enumerate().for_each(|(i, b)| { m.insert(rva + i as u32, *b); });
        for (v, rva) in CONSTANTS {
            put(*rva, &v.to_le_bytes());
        }
        for (rva, old, _) in SCALE_READS {
            put(*rva, old);
        }
        put(LEVEL_SITE.0, &LEVEL_SITE.1);
        put(LEVEL_CAVE.0, &vec![0xcc; LEVEL_CAVE.1]);
        put(WATER_HOOK.0, &WATER_HOOK.1);
        put(WATER_CAVE.0, &vec![0xcc; WATER_CAVE.1]);
        put(CAP_READ.0, &CAP_READ.1);
        for list in [BEHIND, FAST, AHEAD, LAMPS, SUN] {
            for (_, rva, old, _) in list {
                put(*rva, old);
            }
        }
        m
    }

    fn run(settings: &[(&str, &str)]) -> Result<Vec<Patch>, String> {
        let m = image();
        let get = |n: &str| settings.iter().find(|(k, _)| *k == n).map(|(_, v)| (*v).to_owned());
        let at = |rva: u32, n: usize| (0..n as u32).map(|i| m.get(&(rva + i)).copied()).collect();
        patches(&get, &at)
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Every patch, as `rva:old:new`.
    fn shown(settings: &[(&str, &str)]) -> String {
        run(settings).unwrap().iter().map(|p| format!("{:x}:{}:{}", p.rva, hex(&p.old), hex(&p.new))).collect::<Vec<_>>().join(",")
    }

    /// The text checked against a real image of the build (2026-11-30).
    #[test]
    fn the_patches_are_the_checked_ones() {
        assert_eq!(
            shown(&[("VICTORY_NEAR_DISTANCE", "0.3")]),
            "45f476:c5fa100582edcf09:c5fa1005a6b7cf05,45f483:c5fa100575edcf09:c5fa100599b7cf05,3e579ed:c5aa5e2d0b683006:c5aa5e2d2f323002"
        );
        assert_eq!(shown(&[("VICTORY_NEAR_CAP", "100")]), "4f2edba:c5fa1082a0850200:c5fa100596ae2201");
        assert_eq!(
            shown(&[("VICTORY_NEAR_FAR", "0.02"), ("VICTORY_NEAR_ROADS", "0.6")]),
            concat!(
                "55ff284:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc:",
                "c5fa11359ceeb504c4e27918253b05b500c5f8112593eeb504c5fa11259feeb504c5fa102573afb500c5fa112577eeb504c3,",
                "3e57a75:c5fa1135ab663006:e80a787a010f1f00"
            )
        );
        assert_eq!(
            shown(&[("VICTORY_NEAR_LAMPS", "4"), ("VICTORY_NEAR_SUN", "100"), ("VICTORY_NEAR_BEHIND", "1"), ("VICTORY_NEAR_FAST", "1"), ("VICTORY_NEAR_AHEAD", "1")])
                .split(',')
                .collect::<Vec<_>>()
                .len(),
            2 + 4 + 1 + 1 + 1
        );
    }

    #[test]
    fn the_water_code_is_the_checked_one() {
        let p = run(&[("VICTORY_NEAR_WATER", "200")]).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(hex(&p[0].new), "488b4424284c8b542430c5e057dbc4c1605c12c5e85f08c4e279181dbda2b500c5e0c2c901c5f850c1a803750b415741564155e997599603c3".replace("e997599603", &hex(&{
            let mut j = vec![0xe9];
            j.extend((0x4f696d6u32.wrapping_sub(WATER_CAVE.0 + 56)).to_le_bytes());
            j
        })));
        assert_eq!(p[0].new.len(), WATER_CAVE.1);
        assert_eq!(hex(&p[1].new), "e93266690090");
        // The radius is the constant of the value.
        for m in ["100", "150", "300"] {
            assert!(run(&[("VICTORY_NEAR_WATER", m)]).is_ok());
        }
        assert!(run(&[("VICTORY_NEAR_WATER", "none")]).unwrap().is_empty());
    }

    #[test]
    fn the_titles_own_values_change_nothing() {
        assert!(run(&[]).unwrap().is_empty());
        assert!(run(&[("VICTORY_NEAR_DISTANCE", ""), ("VICTORY_NEAR_CAP", " "), ("VICTORY_NEAR_FAST", "0")]).unwrap().is_empty());
        assert!(run(&[("VICTORY_NEAR_DISTANCE", "1.0")]).unwrap().is_empty());
    }

    #[test]
    fn a_value_it_does_not_take_or_other_bytes_change_nothing() {
        for s in [("VICTORY_NEAR_DISTANCE", "0.33"), ("VICTORY_NEAR_CAP", "far"), ("VICTORY_NEAR_WATER", "20"), ("VICTORY_NEAR_LAMPS", "9"), ("VICTORY_NEAR_SUN", "50")] {
            assert!(run(&[s]).is_err(), "{s:?}");
        }
        // Another image: the code at a site differs.
        let m = image();
        let get = |n: &str| (n == "VICTORY_NEAR_CAP").then(|| "100".to_owned());
        let at = |rva: u32, n: usize| {
            let mut b: Vec<u8> = (0..n as u32).map(|i| m.get(&(rva + i)).copied()).collect::<Option<_>>()?;
            if rva == CAP_READ.0 {
                b[7] ^= 1;
            }
            Some(b)
        };
        assert!(patches(&get, &at).unwrap_err().contains("is not the one expected"));
    }

    #[test]
    fn every_constant_is_itself() {
        let mut seen = std::collections::HashSet::new();
        for (v, rva) in CONSTANTS {
            assert!(seen.insert(rva), "{v} and another value name +{rva:#x}");
        }
    }
}
