//! The system calls that a builder may not use.
//!
//! The archive of an output has neither extended attributes nor the bits that let a program run as
//! its owner, and these would let a builder act outside the build. They fail as on a file system
//! that does not support them.

use libc::{
    BPF_ABS, BPF_ALU, BPF_AND, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W,
    EOPNOTSUPP, EPERM, S_ISGID, S_ISUID, SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO,
    SECCOMP_RET_KILL_PROCESS,
};
use seccompiler::sock_filter;

/// The numbers of the system calls of an architecture.
struct Architecture {
    /// The number of the architecture for `audit`.
    id: u32,
    /// The calls that set the mode of a file, each with the index of the argument with the mode.
    set_mode: &'static [(u32, u32)],
    /// The first and last numbers of the calls that set, get or list extended attributes.
    attributes: [(u32, u32); 2],
}

/// `setxattrat`, `getxattrat` and `listxattrat`, which have the same numbers everywhere.
const ATTRIBUTES_AT: (u32, u32) = (463, 465);

/// The architectures whose programs this system may run.
const ARCHITECTURES: &[Architecture] = if cfg!(target_arch = "x86_64") {
    &[
        Architecture {
            id: 0xc000_003e, // x86-64
            set_mode: &[(90, 1), (91, 1), (268, 2), (452, 2)],
            attributes: [(188, 196), ATTRIBUTES_AT],
        },
        Architecture {
            id: 0x4000_0003, // i386
            set_mode: &[(15, 1), (94, 1), (306, 2), (452, 2)],
            attributes: [(226, 234), ATTRIBUTES_AT],
        },
    ]
} else if cfg!(target_arch = "aarch64") {
    &[
        Architecture {
            id: 0xc000_00b7, // AArch64
            set_mode: &[(52, 1), (53, 2), (452, 2)],
            attributes: [(5, 13), ATTRIBUTES_AT],
        },
        Architecture {
            id: 0x4000_0028, // Arm
            set_mode: &[(15, 1), (94, 1), (333, 2), (452, 2)],
            attributes: [(226, 234), ATTRIBUTES_AT],
        },
    ]
} else {
    panic!("the numbers of the system calls of this architecture are not known")
};

/// The bit in the numbers of the calls of x32, a variant of x86-64.
const X32: u32 = 0x4000_0000;

/// Makes the system calls fail for this process and those that it starts.
pub(super) fn apply() -> Result<(), seccompiler::Error> {
    seccompiler::apply_filter(&filter())
}

/// The program that the kernel runs for each system call. It reads the fields of `seccomp_data`:
/// the number at offset 0, the architecture at 4 and the arguments from 16, of 8 bytes each.
fn filter() -> Vec<sock_filter> {
    let load = |offset| statement(BPF_LD | BPF_W | BPF_ABS, offset);
    let refuse = |error: i32| statement(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | error.cast_unsigned());
    let allow = statement(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
    let mut filter = vec![load(4)];
    for Architecture { id, set_mode, attributes } in ARCHITECTURES {
        let mut calls = vec![load(0), statement(BPF_ALU | BPF_AND | BPF_K, !X32)];
        for (number, argument) in *set_mode {
            calls.extend([
                jump(BPF_JEQ, *number, 0, 4),
                load(16 + 8 * argument),
                jump(BPF_JSET, S_ISUID | S_ISGID, 0, 1),
                refuse(EPERM),
                allow.clone(),
            ]);
        }
        for number in attributes.iter().flat_map(|(first, last)| *first..=*last) {
            calls.extend([jump(BPF_JEQ, number, 0, 1), refuse(EOPNOTSUPP)]);
        }
        calls.push(allow.clone());
        let length = u8::try_from(calls.len()).expect("the calls are few");
        filter.push(jump(BPF_JEQ, *id, 0, length));
        filter.extend(calls);
    }
    filter.push(statement(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));
    filter
}

fn statement(code: u32, k: u32) -> sock_filter {
    instruction(code, k, 0, 0)
}

/// Compares with `k`, and skips `then` instructions if it holds and `otherwise` if it does not.
fn jump(comparison: u32, k: u32, then: u8, otherwise: u8) -> sock_filter {
    instruction(BPF_JMP | comparison | BPF_K, k, then, otherwise)
}

fn instruction(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    let code = u16::try_from(code).expect("a code has 16 bits");
    sock_filter { code, jt, jf, k }
}
