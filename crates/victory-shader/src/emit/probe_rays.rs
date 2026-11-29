//! A shorter walk for the title's screen probes' rays
//! (`indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays`, 39f0e9aeb156a61c;
//! about 4 ms a frame on an RX 7800 XT).
//!
//! Each workgroup of that program takes one probe and, for its rays, walks
//! a 3D box of cells of a grid (t123: table dword 400, a 32-bit typed
//! buffer) with scalar code unrolled some 1,900 times: a cell is read, the
//! wave waits for it, and while its bit `0x20000000` is set the walk goes on
//! to the next cell. The first cell without it ends the walk and sets bit 8
//! of the ray's flags (`s27 | 8`); a box whose every cell has it runs to its
//! end with the flags unchanged. It is the wait on every cell, one after the
//! other, that costs.
//!
//! `VICTORY_PROBE_RAYS_SHORT=1` makes every read of that grid in that program
//! give 0, so each walk ends at its first cell, with bit 8 set: the records
//! the program writes keep their shape, but every ray is flagged the way a
//! ray whose box has a cell without the bit is. What bit 8 means to the
//! programs after it (to trace it or not) is not known, so it is off unless
//! asked for. Setting the bit instead would make every walk the longest.
//!
//! The translator reads the switch, so the shader cache keys on it (the
//! build lists every `VICTORY_*` name in this crate's source).

use std::collections::HashMap;

use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{self, Reg, Value};

/// Whether the walk is cut short (`VICTORY_PROBE_RAYS_SHORT=1`).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PROBE_RAYS_SHORT").is_ok_and(|v| matches!(v.trim(), "1" | "on"))
    })
}

/// The program, by its name in the container.
pub fn is_target(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_ScreenProbes_ActivateRays";
    container.windows(NAME.len()).any(|w| w == NAME)
}

/// Byte offset in the table of the grid's descriptor (dword 400).
const GRID: i32 = 400 * 4;
/// The SGPR pair the program's tables arrive in.
const TABLE: u8 = 4;

/// Replaces in `code` every `buffer_load_format_x` whose descriptor is the
/// four dwords one `s_load_dwordx4` reads at byte [`GRID`] of the table in
/// `s[4:5]` with `v_mov_b32 vD, 0` and an `s_nop`; returns how many. Code
/// it cannot build or reads that do not match plainly are left alone.
pub fn patch(code: &mut [u8], wave64: bool, vgprs: u16) -> usize {
    let Ok(p) = ir::build(code, wave64, vgprs) else {
        return 0;
    };
    let table = p.inputs.iter().find(|i| i.0 == Reg::S(TABLE)).map(|i| i.1);
    // Values that are the grid's descriptor: the value, and which dword.
    let mut grid: HashMap<Value, u8> = HashMap::new();
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        if inst.name() != "s_load_dwordx4" {
            continue;
        }
        let Fields::Smem {
            data: Some(Operand::Scalar { code: first, .. }),
            base: Operand::Scalar { code: base, .. },
            offset: GRID,
            soffset: Operand::Scalar { code: NULL, .. },
            ..
        } = inst.fields
        else {
            continue;
        };
        if base != TABLE || table.is_none() || inst.read(Reg::S(TABLE)) != table {
            continue;
        }
        for k in 0..4u8 {
            if let Some(v) = inst.write(Reg::S(first + k)) {
                grid.insert(v, k);
            }
        }
    }
    let mut at = Vec::new();
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        if inst.name() != "buffer_load_format_x" {
            continue;
        }
        let Fields::Buffer {
            data: Some(Operand::Vector { reg, .. }),
            rsrc: Operand::Scalar { code: first, .. },
            tfe: false,
            lds: false,
            ..
        } = inst.fields
        else {
            continue;
        };
        let is_grid = (0..4u8).all(|k| inst.read(Reg::S(first + k)).and_then(|v| grid.get(&v)) == Some(&k));
        if is_grid && inst.machine.words.len() == 2 {
            at.push((inst.machine.offset, reg));
        }
    }
    at.sort_unstable();
    at.dedup();
    for &(offset, reg) in &at {
        // VOP1 v_mov_b32 vD, 0 (inline constant 128), then s_nop 0.
        let mov = 0x7E00_0000 | u32::from(reg) << 17 | 1 << 9 | 128;
        code[offset..offset + 4].copy_from_slice(&mov.to_le_bytes());
        code[offset + 4..offset + 8].copy_from_slice(&0xBF80_0000u32.to_le_bytes());
    }
    at.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// `s_load_dwordx4 s[12:15], s[4:5], offset`.
    fn load(offset: u32) -> [u32; 2] {
        [0xF400_0000 | 2 << 18 | 12 << 6 | 4 >> 1, offset | 0x7D << 25]
    }

    /// `buffer_load_format_x v13, v13, s[12:15], 0 idxen`.
    const FORMAT_X: [u32; 2] = [0xE000_0000 | 1 << 13, 13 | 13 << 8 | 3 << 16 | 0x80 << 24];
    const WAIT: u32 = 0xBF8C_0000;
    /// `v_readfirstlane_b32 s8, v13`.
    const FIRST: u32 = 0x7E00_0000 | 8 << 17 | 2 << 9 | (256 + 13);
    const END: u32 = 0xBF81_0000;

    fn program(offset: u32) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend(load(offset));
        w.push(WAIT);
        w.extend(FORMAT_X);
        w.push(WAIT);
        w.push(FIRST);
        w.push(END);
        bytes(&w)
    }

    fn names(code: &[u8]) -> Vec<&'static str> {
        crate::gfx10::decode(code).unwrap().iter().map(|i| i.name().unwrap_or("?")).collect()
    }

    #[test]
    fn reads_of_the_grid_become_zero() {
        let mut code = program(GRID as u32);
        assert!(names(&code).contains(&"buffer_load_format_x"));
        assert_eq!(patch(&mut code, false, 32), 1);
        let after = names(&code);
        assert!(!after.contains(&"buffer_load_format_x"));
        let list = crate::gfx10::decode(&code).unwrap();
        let mov = list.iter().find(|i| i.name() == Some("v_mov_b32")).unwrap();
        let Fields::Valu(v) = mov.fields(false) else { panic!() };
        assert_eq!(v.dst, Some(Operand::Vector { reg: 13, dwords: 1 }));
        assert_eq!(v.src.first(), Some(&Operand::Const(128)));
        // The rest still builds.
        ir::build(&code, false, 32).unwrap();
    }

    #[test]
    fn other_buffers_stay() {
        let mut code = program(0x180);
        let was = code.clone();
        assert_eq!(patch(&mut code, false, 32), 0);
        assert_eq!(code, was);
    }

    #[test]
    fn by_name() {
        assert!(is_target(b"..indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays_d60186e6_Wrapped.."));
        assert!(!is_target(b"CS_ScreenProbe_RayMiss_80a88544"));
    }
}
