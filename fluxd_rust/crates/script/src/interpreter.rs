//! Pure-Rust 1:1 port of the C++ Flux (`fluxd` v9.1.0) script interpreter.
//!
//! Matches `fluxd/src/script/interpreter.cpp` and `fluxd/src/script/script.cpp`:
//! - All standard Bitcoin/Zcash Script opcodes, altstack, and 4-byte/5-byte `CScriptNum` math
//! - Consensus resource limits (`MAX_SCRIPT_SIZE`, `MAX_SCRIPT_ELEMENT_SIZE`, `MAX_OPS_PER_SCRIPT`,
//!   `MAX_STACK_SIZE`, `MAX_PUBKEYS_PER_MULTISIG`)
//! - Unconditional rejection of disabled opcodes (including `OP_CODESEPARATOR`) and
//!   `OP_VERIF`/`OP_VERNOTIF` even inside unexecuted `OP_IF` branches
//! - Syntactic BIP 66 strict DER checking, `LOW_S`, `STRICTENC`, `MINIMALDATA`, `NULLDUMMY`,
//!   `SIGPUSHONLY`, `CLEANSTACK`, `DISCOURAGE_UPGRADABLE_NOPS`, and `CHECKLOCKTIMEVERIFY`
//! - Flux/Zcash signature verification (no `FindAndDelete`, normalized low-S ECDSA verify,
//!   Sprout + Overwinter + Sapling sighash dispatch)

use fluxd_primitives::hash::{sha256, sha256d};
use fluxd_primitives::transaction::Transaction;
use ripemd::{Digest as RipemdDigest, Ripemd160};
use secp256k1::{ecdsa::Signature, Message, PublicKey};
use sha1::Sha1;

use crate::secp::secp256k1_verify;
use crate::sighash::{
    signature_hash_with_precomputed, PrecomputedTransactionData, SighashType, SIGHASH_ALL,
    SIGHASH_ANYONECANPAY, SIGHASH_SINGLE,
};

pub type ScriptFlags = u32;

pub const SCRIPT_VERIFY_NONE: ScriptFlags = 0;
pub const SCRIPT_VERIFY_P2SH: ScriptFlags = 1 << 0;
pub const SCRIPT_VERIFY_STRICTENC: ScriptFlags = 1 << 1;
pub const SCRIPT_VERIFY_LOW_S: ScriptFlags = 1 << 3;
pub const SCRIPT_VERIFY_NULLDUMMY: ScriptFlags = 1 << 4;
pub const SCRIPT_VERIFY_SIGPUSHONLY: ScriptFlags = 1 << 5;
pub const SCRIPT_VERIFY_MINIMALDATA: ScriptFlags = 1 << 6;
pub const SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS: ScriptFlags = 1 << 7;
pub const SCRIPT_VERIFY_CLEANSTACK: ScriptFlags = 1 << 8;
pub const SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY: ScriptFlags = 1 << 9;

pub const MANDATORY_SCRIPT_VERIFY_FLAGS: ScriptFlags = SCRIPT_VERIFY_P2SH;
pub const STANDARD_SCRIPT_VERIFY_FLAGS: ScriptFlags = MANDATORY_SCRIPT_VERIFY_FLAGS
    | SCRIPT_VERIFY_STRICTENC
    | SCRIPT_VERIFY_MINIMALDATA
    | SCRIPT_VERIFY_NULLDUMMY
    | SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS
    | SCRIPT_VERIFY_CLEANSTACK
    | SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY
    | SCRIPT_VERIFY_LOW_S;
pub const BLOCK_SCRIPT_VERIFY_FLAGS: ScriptFlags =
    SCRIPT_VERIFY_P2SH | SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY;

pub const MAX_SCRIPT_SIZE: usize = 10_000;
pub const MAX_SCRIPT_ELEMENT_SIZE: usize = 520;
pub const MAX_OPS_PER_SCRIPT: i32 = 201;
pub const MAX_STACK_SIZE: usize = 1_000;
pub const MAX_PUBKEYS_PER_MULTISIG: i32 = 20;
const LOCKTIME_THRESHOLD: i64 = 500_000_000;

// Push value opcodes
const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1NEGATE: u8 = 0x4f;
#[cfg(test)]
const OP_RESERVED: u8 = 0x50;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;

// Control opcodes
const OP_NOP: u8 = 0x61;
const OP_IF: u8 = 0x63;
const OP_NOTIF: u8 = 0x64;
const OP_ELSE: u8 = 0x67;
const OP_ENDIF: u8 = 0x68;
const OP_VERIFY: u8 = 0x69;
const OP_RETURN: u8 = 0x6a;

// Stack opcodes
const OP_TOALTSTACK: u8 = 0x6b;
const OP_FROMALTSTACK: u8 = 0x6c;
const OP_2DROP: u8 = 0x6d;
const OP_2DUP: u8 = 0x6e;
const OP_3DUP: u8 = 0x6f;
const OP_2OVER: u8 = 0x70;
const OP_2ROT: u8 = 0x71;
const OP_2SWAP: u8 = 0x72;
const OP_IFDUP: u8 = 0x73;
const OP_DEPTH: u8 = 0x74;
const OP_DROP: u8 = 0x75;
const OP_DUP: u8 = 0x76;
const OP_NIP: u8 = 0x77;
const OP_OVER: u8 = 0x78;
const OP_PICK: u8 = 0x79;
const OP_ROLL: u8 = 0x7a;
const OP_ROT: u8 = 0x7b;
const OP_SWAP: u8 = 0x7c;
const OP_TUCK: u8 = 0x7d;

// Splice opcodes
const OP_CAT: u8 = 0x7e;
const OP_SUBSTR: u8 = 0x7f;
const OP_LEFT: u8 = 0x80;
const OP_RIGHT: u8 = 0x81;
const OP_SIZE: u8 = 0x82;

// Bitwise logic opcodes
const OP_INVERT: u8 = 0x83;
const OP_AND: u8 = 0x84;
const OP_OR: u8 = 0x85;
const OP_XOR: u8 = 0x86;
const OP_EQUAL: u8 = 0x87;
const OP_EQUALVERIFY: u8 = 0x88;

// Numeric opcodes
const OP_1ADD: u8 = 0x8b;
const OP_1SUB: u8 = 0x8c;
const OP_2MUL: u8 = 0x8d;
const OP_2DIV: u8 = 0x8e;
const OP_NEGATE: u8 = 0x8f;
const OP_ABS: u8 = 0x90;
const OP_NOT: u8 = 0x91;
const OP_0NOTEQUAL: u8 = 0x92;
const OP_ADD: u8 = 0x93;
const OP_SUB: u8 = 0x94;
const OP_MUL: u8 = 0x95;
const OP_DIV: u8 = 0x96;
const OP_MOD: u8 = 0x97;
const OP_LSHIFT: u8 = 0x98;
const OP_RSHIFT: u8 = 0x99;
const OP_BOOLAND: u8 = 0x9a;
const OP_BOOLOR: u8 = 0x9b;
const OP_NUMEQUAL: u8 = 0x9c;
const OP_NUMEQUALVERIFY: u8 = 0x9d;
const OP_NUMNOTEQUAL: u8 = 0x9e;
const OP_LESSTHAN: u8 = 0x9f;
const OP_GREATERTHAN: u8 = 0xa0;
const OP_LESSTHANOREQUAL: u8 = 0xa1;
const OP_GREATERTHANOREQUAL: u8 = 0xa2;
const OP_MIN: u8 = 0xa3;
const OP_MAX: u8 = 0xa4;
const OP_WITHIN: u8 = 0xa5;

// Crypto opcodes
const OP_RIPEMD160: u8 = 0xa6;
const OP_SHA1: u8 = 0xa7;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_HASH256: u8 = 0xaa;
const OP_CODESEPARATOR: u8 = 0xab;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKSIGVERIFY: u8 = 0xad;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_CHECKMULTISIGVERIFY: u8 = 0xaf;

// Expansion / NOP opcodes
const OP_NOP1: u8 = 0xb0;
const OP_CHECKLOCKTIMEVERIFY: u8 = 0xb1;
const OP_NOP3: u8 = 0xb2;
const OP_NOP10: u8 = 0xb9;

#[derive(Debug, Eq, PartialEq)]
pub enum ScriptError {
    StackUnderflow,
    EvalFalse,
    InvalidOpcode,
    DisabledOpcode,
    ScriptSize,
    PushSize,
    OpCount,
    StackSize,
    SigEncoding,
    PubkeyEncoding,
    SigHashType,
    SigCheck,
    SigPushOnly,
    NullDummy,
    LockTime,
    MinimalData,
    CleanStack,
    DiscourageUpgradableNops,
    UnbalancedConditional,
    ScriptError(&'static str),
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptError::StackUnderflow => write!(f, "script stack underflow"),
            ScriptError::EvalFalse => write!(f, "script evaluated to false"),
            ScriptError::InvalidOpcode => write!(f, "invalid opcode"),
            ScriptError::DisabledOpcode => write!(f, "disabled opcode"),
            ScriptError::ScriptSize => write!(f, "script size limit exceeded"),
            ScriptError::PushSize => write!(f, "push value size limit exceeded"),
            ScriptError::OpCount => write!(f, "operation limit exceeded"),
            ScriptError::StackSize => write!(f, "stack size limit exceeded"),
            ScriptError::SigEncoding => write!(f, "invalid signature encoding"),
            ScriptError::PubkeyEncoding => write!(f, "invalid public key encoding"),
            ScriptError::SigHashType => write!(f, "invalid sighash type"),
            ScriptError::SigCheck => write!(f, "signature check failed"),
            ScriptError::SigPushOnly => write!(f, "scriptSig is not push-only"),
            ScriptError::NullDummy => write!(f, "null dummy element required"),
            ScriptError::LockTime => write!(f, "locktime check failed"),
            ScriptError::MinimalData => write!(f, "non-minimal push or number encoding"),
            ScriptError::CleanStack => write!(f, "stack must contain exactly one item"),
            ScriptError::DiscourageUpgradableNops => write!(f, "upgradable NOP discouraged"),
            ScriptError::UnbalancedConditional => write!(f, "unbalanced conditional"),
            ScriptError::ScriptError(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ScriptError {}

pub fn verify_script(
    script_sig: &[u8],
    script_pubkey: &[u8],
    tx: &Transaction,
    input_index: usize,
    amount: i64,
    flags: ScriptFlags,
    consensus_branch_id: u32,
) -> Result<(), ScriptError> {
    verify_script_with_precomputed(
        script_sig,
        script_pubkey,
        tx,
        input_index,
        amount,
        flags,
        consensus_branch_id,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn verify_script_with_precomputed(
    script_sig: &[u8],
    script_pubkey: &[u8],
    tx: &Transaction,
    input_index: usize,
    amount: i64,
    flags: ScriptFlags,
    consensus_branch_id: u32,
    precomputed: Option<&PrecomputedTransactionData>,
) -> Result<(), ScriptError> {
    if (flags & SCRIPT_VERIFY_SIGPUSHONLY) != 0 && !is_push_only(script_sig) {
        return Err(ScriptError::SigPushOnly);
    }

    let checker = TransactionSignatureChecker {
        tx,
        input_index,
        amount,
        consensus_branch_id,
        precomputed,
    };

    let mut stack: Vec<Vec<u8>> = Vec::with_capacity(16);
    eval_script(script_sig, &mut stack, flags, &checker)?;

    let mut stack_copy = if (flags & SCRIPT_VERIFY_P2SH) != 0 {
        stack.clone()
    } else {
        Vec::new()
    };

    eval_script(script_pubkey, &mut stack, flags, &checker)?;

    if stack.is_empty() || !cast_to_bool(stack.last().unwrap()) {
        return Err(ScriptError::EvalFalse);
    }

    if (flags & SCRIPT_VERIFY_P2SH) != 0 && is_p2sh(script_pubkey) {
        if !is_push_only(script_sig) {
            return Err(ScriptError::SigPushOnly);
        }

        std::mem::swap(&mut stack, &mut stack_copy);
        let redeem_script = stack.pop().ok_or(ScriptError::EvalFalse)?;
        eval_script(&redeem_script, &mut stack, flags, &checker)?;

        if stack.is_empty() || !cast_to_bool(stack.last().unwrap()) {
            return Err(ScriptError::EvalFalse);
        }
    }

    if (flags & SCRIPT_VERIFY_CLEANSTACK) != 0 && stack.len() != 1 {
        return Err(ScriptError::CleanStack);
    }

    Ok(())
}

/// Counts sigops in a single script, matching C++ `CScript::GetSigOpCount(bool fAccurate)`.
pub fn script_sigop_count(script: &[u8], accurate: bool) -> usize {
    let mut count = 0usize;
    let mut pc = 0usize;
    let mut last_opcode: Option<u8> = None;

    while pc < script.len() {
        let Ok((opcode, _)) = get_op(script, &mut pc) else {
            break;
        };
        if opcode == OP_CHECKSIG || opcode == OP_CHECKSIGVERIFY {
            count += 1;
        } else if opcode == OP_CHECKMULTISIG || opcode == OP_CHECKMULTISIGVERIFY {
            if accurate {
                if let Some(prev) = last_opcode {
                    if (OP_1..=OP_16).contains(&prev) {
                        count += (prev - OP_1 + 1) as usize;
                    } else {
                        count += MAX_PUBKEYS_PER_MULTISIG as usize;
                    }
                } else {
                    count += MAX_PUBKEYS_PER_MULTISIG as usize;
                }
            } else {
                count += MAX_PUBKEYS_PER_MULTISIG as usize;
            }
        }
        last_opcode = Some(opcode);
    }
    count
}

/// Counts P2SH redeem-script sigops for an input, matching C++ `CScript::GetSigOpCount(scriptSig)`.
pub fn p2sh_sigop_count(script_pubkey: &[u8], script_sig: &[u8]) -> usize {
    if !is_p2sh(script_pubkey) {
        return script_sigop_count(script_pubkey, true);
    }
    let mut pc = 0usize;
    let mut last_data: &[u8] = &[];
    while pc < script_sig.len() {
        let Ok((opcode, data)) = get_op(script_sig, &mut pc) else {
            return 0;
        };
        if opcode > OP_16 {
            return 0;
        }
        last_data = data;
    }
    script_sigop_count(last_data, true)
}

/// Matches C++ `CScript::IsPushOnly()` (`script.cpp:227-240`):
/// every opcode in `script` must be `<= OP_16` (including `OP_RESERVED = 0x50`)
/// and all immediate pushdata lengths must be complete.
pub fn is_push_only(script: &[u8]) -> bool {
    let mut pc = 0usize;
    while pc < script.len() {
        let Ok((opcode, _)) = get_op(script, &mut pc) else {
            return false;
        };
        if opcode > OP_16 {
            return false;
        }
    }
    true
}

struct TransactionSignatureChecker<'a> {
    tx: &'a Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    precomputed: Option<&'a PrecomputedTransactionData>,
}

impl<'a> TransactionSignatureChecker<'a> {
    fn check_sig(&self, vch_sig: &[u8], vch_pubkey: &[u8], script_code: &[u8]) -> bool {
        if vch_sig.is_empty() {
            return false;
        }
        // Mirror C++ CPubKey::IsValid() + secp256k1_ec_pubkey_parse:
        // invalid pubkey returns false (pushes 0), never aborts the script.
        let Ok(pubkey) = PublicKey::from_slice(vch_pubkey) else {
            return false;
        };

        let hash_type = *vch_sig.last().unwrap() as u32;
        let der = &vch_sig[..vch_sig.len() - 1];
        if der.is_empty() {
            return false;
        }

        let Ok(sighash) = signature_hash_with_precomputed(
            self.tx,
            Some(self.input_index),
            script_code,
            self.amount,
            SighashType(hash_type),
            self.consensus_branch_id,
            self.precomputed,
        ) else {
            return false;
        };

        let Ok(mut sig) = Signature::from_der(der) else {
            return false;
        };
        // Mirror C++ CPubKey::Verify (pubkey.cpp:36): normalize S before verify.
        sig.normalize_s();

        let Ok(msg) = Message::from_digest_slice(&sighash) else {
            return false;
        };
        secp256k1_verify().verify_ecdsa(&msg, &sig, &pubkey).is_ok()
    }

    fn check_lock_time(&self, n_lock_time: i64) -> bool {
        let tx_lock_time = self.tx.lock_time as i64;
        let same_type = (tx_lock_time < LOCKTIME_THRESHOLD && n_lock_time < LOCKTIME_THRESHOLD)
            || (tx_lock_time >= LOCKTIME_THRESHOLD && n_lock_time >= LOCKTIME_THRESHOLD);
        if !same_type {
            return false;
        }
        if n_lock_time > tx_lock_time {
            return false;
        }
        let Some(txin) = self.tx.vin.get(self.input_index) else {
            return false;
        };
        if txin.sequence == u32::MAX {
            return false;
        }
        true
    }
}

fn eval_script(
    script: &[u8],
    stack: &mut Vec<Vec<u8>>,
    flags: ScriptFlags,
    checker: &TransactionSignatureChecker<'_>,
) -> Result<(), ScriptError> {
    if script.len() > MAX_SCRIPT_SIZE {
        return Err(ScriptError::ScriptSize);
    }

    let mut pc = 0usize;
    let mut vf_exec: Vec<bool> = Vec::new();
    let mut altstack: Vec<Vec<u8>> = Vec::new();
    let mut n_op_count: i32 = 0;
    let f_require_minimal = (flags & SCRIPT_VERIFY_MINIMALDATA) != 0;

    while pc < script.len() {
        let f_exec = !vf_exec.contains(&false);

        let (opcode, push_data) = get_op(script, &mut pc)?;
        if push_data.len() > MAX_SCRIPT_ELEMENT_SIZE {
            return Err(ScriptError::PushSize);
        }

        // Note: OP_RESERVED (0x50 <= OP_16) does not count towards the opcode limit.
        if opcode > OP_16 {
            n_op_count += 1;
            if n_op_count > MAX_OPS_PER_SCRIPT {
                return Err(ScriptError::OpCount);
            }
        }

        // Disabled opcodes fail unconditionally, even inside unexecuted IF branches.
        if is_disabled_opcode(opcode) {
            return Err(ScriptError::DisabledOpcode);
        }

        if f_exec && opcode <= OP_PUSHDATA4 {
            if f_require_minimal && !check_minimal_push(push_data, opcode) {
                return Err(ScriptError::MinimalData);
            }
            stack.push(push_data.to_vec());
        } else if f_exec || (OP_IF..=OP_ENDIF).contains(&opcode) {
            match opcode {
                // Push constants
                OP_1NEGATE | OP_1..=OP_16 => {
                    let value = (opcode as i64) - ((OP_1 as i64) - 1);
                    stack.push(encode_script_num(value));
                }

                // Control
                OP_NOP => {}

                OP_CHECKLOCKTIMEVERIFY => {
                    if (flags & SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY) == 0 {
                        if (flags & SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS) != 0 {
                            return Err(ScriptError::DiscourageUpgradableNops);
                        }
                    } else {
                        let top = stack.last().ok_or(ScriptError::StackUnderflow)?;
                        // BIP 65 accepts up to 5-byte script numbers (up to 2^39 - 1).
                        let lock_time = decode_script_num(top, f_require_minimal, 5)?;
                        if lock_time < 0 {
                            return Err(ScriptError::LockTime);
                        }
                        if !checker.check_lock_time(lock_time) {
                            return Err(ScriptError::LockTime);
                        }
                    }
                }

                OP_NOP1 | OP_NOP3..=OP_NOP10 => {
                    if (flags & SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS) != 0 {
                        return Err(ScriptError::DiscourageUpgradableNops);
                    }
                }

                OP_IF | OP_NOTIF => {
                    let mut value = false;
                    if f_exec {
                        let top = stack.pop().ok_or(ScriptError::UnbalancedConditional)?;
                        value = cast_to_bool(&top);
                        if opcode == OP_NOTIF {
                            value = !value;
                        }
                    }
                    vf_exec.push(value);
                }

                OP_ELSE => {
                    let last = vf_exec
                        .last_mut()
                        .ok_or(ScriptError::UnbalancedConditional)?;
                    *last = !*last;
                }

                OP_ENDIF => {
                    if vf_exec.pop().is_none() {
                        return Err(ScriptError::UnbalancedConditional);
                    }
                }

                OP_VERIFY => {
                    let top = stack.last().ok_or(ScriptError::StackUnderflow)?;
                    if cast_to_bool(top) {
                        stack.pop();
                    } else {
                        return Err(ScriptError::EvalFalse);
                    }
                }

                OP_RETURN => {
                    return Err(ScriptError::EvalFalse);
                }

                // Stack ops
                OP_TOALTSTACK => {
                    let top = stack.pop().ok_or(ScriptError::StackUnderflow)?;
                    altstack.push(top);
                }

                OP_FROMALTSTACK => {
                    let top = altstack.pop().ok_or(ScriptError::StackUnderflow)?;
                    stack.push(top);
                }

                OP_2DROP => {
                    if stack.len() < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack.pop();
                    stack.pop();
                }

                OP_2DUP => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let v1 = stack[len - 2].clone();
                    let v2 = stack[len - 1].clone();
                    stack.push(v1);
                    stack.push(v2);
                }

                OP_3DUP => {
                    let len = stack.len();
                    if len < 3 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let v1 = stack[len - 3].clone();
                    let v2 = stack[len - 2].clone();
                    let v3 = stack[len - 1].clone();
                    stack.push(v1);
                    stack.push(v2);
                    stack.push(v3);
                }

                OP_2OVER => {
                    let len = stack.len();
                    if len < 4 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let v1 = stack[len - 4].clone();
                    let v2 = stack[len - 3].clone();
                    stack.push(v1);
                    stack.push(v2);
                }

                OP_2ROT => {
                    let len = stack.len();
                    if len < 6 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack[len - 6..].rotate_left(2);
                }

                OP_2SWAP => {
                    let len = stack.len();
                    if len < 4 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack.swap(len - 4, len - 2);
                    stack.swap(len - 3, len - 1);
                }

                OP_IFDUP => {
                    let top = stack.last().ok_or(ScriptError::StackUnderflow)?;
                    if cast_to_bool(top) {
                        let dup = top.clone();
                        stack.push(dup);
                    }
                }

                OP_DEPTH => {
                    stack.push(encode_script_num(stack.len() as i64));
                }

                OP_DROP => {
                    if stack.pop().is_none() {
                        return Err(ScriptError::StackUnderflow);
                    }
                }

                OP_DUP => {
                    let top = stack.last().ok_or(ScriptError::StackUnderflow)?.clone();
                    stack.push(top);
                }

                OP_NIP => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack.remove(len - 2);
                }

                OP_OVER => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let v = stack[len - 2].clone();
                    stack.push(v);
                }

                OP_PICK | OP_ROLL => {
                    if stack.len() < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let n = decode_script_num(stack.last().unwrap(), f_require_minimal, 4)?
                        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    stack.pop();
                    if n < 0 || (n as usize) >= stack.len() {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let idx = stack.len() - 1 - (n as usize);
                    let elem = if opcode == OP_ROLL {
                        stack.remove(idx)
                    } else {
                        stack[idx].clone()
                    };
                    stack.push(elem);
                }

                OP_ROT => {
                    let len = stack.len();
                    if len < 3 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack.swap(len - 3, len - 2);
                    stack.swap(len - 2, len - 1);
                }

                OP_SWAP => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    stack.swap(len - 2, len - 1);
                }

                OP_TUCK => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let top = stack[len - 1].clone();
                    stack.insert(len - 2, top);
                }

                OP_SIZE => {
                    let top = stack.last().ok_or(ScriptError::StackUnderflow)?;
                    let len = top.len() as i64;
                    stack.push(encode_script_num(len));
                }

                // Bitwise logic
                OP_EQUAL | OP_EQUALVERIFY => {
                    if stack.len() < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let v2 = stack.pop().unwrap();
                    let v1 = stack.pop().unwrap();
                    let equal = v1 == v2;
                    if opcode == OP_EQUALVERIFY {
                        if !equal {
                            return Err(ScriptError::EvalFalse);
                        }
                    } else {
                        stack.push(bool_to_vec(equal));
                    }
                }

                // Unary numeric ops
                OP_1ADD | OP_1SUB | OP_NEGATE | OP_ABS | OP_NOT | OP_0NOTEQUAL => {
                    let top = stack.last().ok_or(ScriptError::StackUnderflow)?;
                    let n = decode_script_num(top, f_require_minimal, 4)?;
                    let out = match opcode {
                        OP_1ADD => n + 1,
                        OP_1SUB => n - 1,
                        OP_NEGATE => -n,
                        OP_ABS => n.abs(),
                        OP_NOT => i64::from(n == 0),
                        OP_0NOTEQUAL => i64::from(n != 0),
                        _ => unreachable!(),
                    };
                    stack.pop();
                    stack.push(encode_script_num(out));
                }

                // Binary numeric ops
                OP_ADD
                | OP_SUB
                | OP_BOOLAND
                | OP_BOOLOR
                | OP_NUMEQUAL
                | OP_NUMEQUALVERIFY
                | OP_NUMNOTEQUAL
                | OP_LESSTHAN
                | OP_GREATERTHAN
                | OP_LESSTHANOREQUAL
                | OP_GREATERTHANOREQUAL
                | OP_MIN
                | OP_MAX => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let n1 = decode_script_num(&stack[len - 2], f_require_minimal, 4)?;
                    let n2 = decode_script_num(&stack[len - 1], f_require_minimal, 4)?;
                    let out = match opcode {
                        OP_ADD => n1 + n2,
                        OP_SUB => n1 - n2,
                        OP_BOOLAND => i64::from(n1 != 0 && n2 != 0),
                        OP_BOOLOR => i64::from(n1 != 0 || n2 != 0),
                        OP_NUMEQUAL | OP_NUMEQUALVERIFY => i64::from(n1 == n2),
                        OP_NUMNOTEQUAL => i64::from(n1 != n2),
                        OP_LESSTHAN => i64::from(n1 < n2),
                        OP_GREATERTHAN => i64::from(n1 > n2),
                        OP_LESSTHANOREQUAL => i64::from(n1 <= n2),
                        OP_GREATERTHANOREQUAL => i64::from(n1 >= n2),
                        OP_MIN => n1.min(n2),
                        OP_MAX => n1.max(n2),
                        _ => unreachable!(),
                    };
                    stack.pop();
                    stack.pop();
                    if opcode == OP_NUMEQUALVERIFY {
                        if out == 0 {
                            return Err(ScriptError::EvalFalse);
                        }
                    } else {
                        stack.push(encode_script_num(out));
                    }
                }

                OP_WITHIN => {
                    let len = stack.len();
                    if len < 3 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let x = decode_script_num(&stack[len - 3], f_require_minimal, 4)?;
                    let min = decode_script_num(&stack[len - 2], f_require_minimal, 4)?;
                    let max = decode_script_num(&stack[len - 1], f_require_minimal, 4)?;
                    let within = min <= x && x < max;
                    stack.pop();
                    stack.pop();
                    stack.pop();
                    stack.push(bool_to_vec(within));
                }

                // Crypto ops
                OP_RIPEMD160 | OP_SHA1 | OP_SHA256 | OP_HASH160 | OP_HASH256 => {
                    let data = stack.pop().ok_or(ScriptError::StackUnderflow)?;
                    let digest = match opcode {
                        OP_RIPEMD160 => Ripemd160::digest(&data).to_vec(),
                        OP_SHA1 => Sha1::digest(&data).to_vec(),
                        OP_SHA256 => sha256(&data).to_vec(),
                        OP_HASH160 => {
                            let first = sha256(&data);
                            Ripemd160::digest(first).to_vec()
                        }
                        OP_HASH256 => sha256d(&data).to_vec(),
                        _ => unreachable!(),
                    };
                    stack.push(digest);
                }

                OP_CHECKSIG | OP_CHECKSIGVERIFY => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let vch_sig = &stack[len - 2];
                    let vch_pubkey = &stack[len - 1];

                    check_signature_encoding(vch_sig, flags)?;
                    check_pubkey_encoding(vch_pubkey, flags)?;

                    let ok = checker.check_sig(vch_sig, vch_pubkey, script);
                    stack.pop();
                    stack.pop();
                    if opcode == OP_CHECKSIGVERIFY {
                        if !ok {
                            return Err(ScriptError::SigCheck);
                        }
                    } else {
                        stack.push(bool_to_vec(ok));
                    }
                }

                OP_CHECKMULTISIG | OP_CHECKMULTISIGVERIFY => {
                    // Exact C++ stack indexing from the top:
                    //   ([sig ...] [pubkey ...] nKeys -- bool)
                    let mut i: usize = 1;
                    if stack.len() < i {
                        return Err(ScriptError::StackUnderflow);
                    }
                    let mut n_keys_count = decode_script_num(
                        &stack[stack.len() - i],
                        f_require_minimal,
                        4,
                    )?
                    .clamp(i32::MIN as i64, i32::MAX as i64)
                        as i32;
                    if !(0..=MAX_PUBKEYS_PER_MULTISIG).contains(&n_keys_count) {
                        return Err(ScriptError::ScriptError("invalid multisig pubkey count"));
                    }
                    n_op_count += n_keys_count;
                    if n_op_count > MAX_OPS_PER_SCRIPT {
                        return Err(ScriptError::OpCount);
                    }
                    i += 1;
                    let mut ikey = i;
                    i += n_keys_count as usize;
                    if stack.len() < i {
                        return Err(ScriptError::StackUnderflow);
                    }

                    let mut n_sigs_count = decode_script_num(
                        &stack[stack.len() - i],
                        f_require_minimal,
                        4,
                    )?
                    .clamp(i32::MIN as i64, i32::MAX as i64)
                        as i32;
                    if n_sigs_count < 0 || n_sigs_count > n_keys_count {
                        return Err(ScriptError::ScriptError("invalid multisig sig count"));
                    }
                    i += 1;
                    let mut isig = i;
                    i += n_sigs_count as usize;
                    if stack.len() < i {
                        return Err(ScriptError::StackUnderflow);
                    }

                    let mut f_success = true;
                    while f_success && n_sigs_count > 0 {
                        let vch_sig = &stack[stack.len() - isig];
                        let vch_pubkey = &stack[stack.len() - ikey];

                        check_signature_encoding(vch_sig, flags)?;
                        check_pubkey_encoding(vch_pubkey, flags)?;

                        let f_ok = checker.check_sig(vch_sig, vch_pubkey, script);
                        if f_ok {
                            isig += 1;
                            n_sigs_count -= 1;
                        }
                        ikey += 1;
                        n_keys_count -= 1;

                        if n_sigs_count > n_keys_count {
                            f_success = false;
                        }
                    }

                    // Clean up stack of actual arguments (matches `while (i-- > 1) popstack(stack)`).
                    let pop_count = i - 1;
                    let new_len = stack.len() - pop_count;
                    stack.truncate(new_len);

                    // Consume the historical extra dummy element.
                    let dummy = stack.pop().ok_or(ScriptError::StackUnderflow)?;
                    if (flags & SCRIPT_VERIFY_NULLDUMMY) != 0 && !dummy.is_empty() {
                        return Err(ScriptError::NullDummy);
                    }

                    if opcode == OP_CHECKMULTISIGVERIFY {
                        if !f_success {
                            return Err(ScriptError::SigCheck);
                        }
                    } else {
                        stack.push(bool_to_vec(f_success));
                    }
                }

                // Includes OP_VER, OP_VERIF, OP_VERNOTIF, OP_RESERVED, OP_RESERVED1, OP_RESERVED2,
                // and any unknown opcodes.
                _ => return Err(ScriptError::InvalidOpcode),
            }
        }

        if stack.len() + altstack.len() > MAX_STACK_SIZE {
            return Err(ScriptError::StackSize);
        }
    }

    if !vf_exec.is_empty() {
        return Err(ScriptError::UnbalancedConditional);
    }

    Ok(())
}

#[inline]
fn is_disabled_opcode(opcode: u8) -> bool {
    matches!(
        opcode,
        OP_CAT
            | OP_SUBSTR
            | OP_LEFT
            | OP_RIGHT
            | OP_INVERT
            | OP_AND
            | OP_OR
            | OP_XOR
            | OP_2MUL
            | OP_2DIV
            | OP_MUL
            | OP_DIV
            | OP_MOD
            | OP_LSHIFT
            | OP_RSHIFT
            | OP_CODESEPARATOR
    )
}

#[inline]
fn get_op<'a>(script: &'a [u8], pc: &mut usize) -> Result<(u8, &'a [u8]), ScriptError> {
    if *pc >= script.len() {
        return Err(ScriptError::InvalidOpcode);
    }
    let opcode = script[*pc];
    *pc += 1;

    if opcode <= OP_PUSHDATA4 {
        let len = if opcode < OP_PUSHDATA1 {
            opcode as usize
        } else if opcode == OP_PUSHDATA1 {
            if script.len() - *pc < 1 {
                return Err(ScriptError::InvalidOpcode);
            }
            let len = script[*pc] as usize;
            *pc += 1;
            len
        } else if opcode == OP_PUSHDATA2 {
            if script.len() - *pc < 2 {
                return Err(ScriptError::InvalidOpcode);
            }
            let len = u16::from_le_bytes([script[*pc], script[*pc + 1]]) as usize;
            *pc += 2;
            len
        } else {
            if script.len() - *pc < 4 {
                return Err(ScriptError::InvalidOpcode);
            }
            let len = u32::from_le_bytes([
                script[*pc],
                script[*pc + 1],
                script[*pc + 2],
                script[*pc + 3],
            ]) as usize;
            *pc += 4;
            len
        };

        if script.len() - *pc < len {
            return Err(ScriptError::InvalidOpcode);
        }
        let data = &script[*pc..*pc + len];
        *pc += len;
        Ok((opcode, data))
    } else {
        Ok((opcode, &[]))
    }
}

#[inline]
fn check_minimal_push(data: &[u8], opcode: u8) -> bool {
    if data.is_empty() {
        opcode == OP_0
    } else if data.len() == 1 && (1..=16).contains(&data[0]) {
        opcode == OP_1 + (data[0] - 1)
    } else if data.len() == 1 && data[0] == 0x81 {
        opcode == OP_1NEGATE
    } else if data.len() <= 75 {
        opcode as usize == data.len()
    } else if data.len() <= 255 {
        opcode == OP_PUSHDATA1
    } else if data.len() <= 65535 {
        opcode == OP_PUSHDATA2
    } else {
        true
    }
}

/// Exact BIP 66 syntactic DER signature + trailing hashtype byte validation,
/// matching C++ `IsValidSignatureEncoding` (`interpreter.cpp:100-163`).
fn is_valid_signature_encoding(sig: &[u8]) -> bool {
    if sig.len() < 9 || sig.len() > 73 {
        return false;
    }
    if sig[0] != 0x30 {
        return false;
    }
    if sig[1] as usize != sig.len() - 3 {
        return false;
    }
    let len_r = sig[3] as usize;
    if 5 + len_r >= sig.len() {
        return false;
    }
    let len_s = sig[5 + len_r] as usize;
    if len_r + len_s + 7 != sig.len() {
        return false;
    }
    if sig[2] != 0x02 {
        return false;
    }
    if len_r == 0 {
        return false;
    }
    if (sig[4] & 0x80) != 0 {
        return false;
    }
    if len_r > 1 && sig[4] == 0x00 && (sig[5] & 0x80) == 0 {
        return false;
    }
    if sig[len_r + 4] != 0x02 {
        return false;
    }
    if len_s == 0 {
        return false;
    }
    if (sig[len_r + 6] & 0x80) != 0 {
        return false;
    }
    if len_s > 1 && sig[len_r + 6] == 0x00 && (sig[len_r + 7] & 0x80) == 0 {
        return false;
    }
    true
}

fn is_low_der_signature(vch_sig: &[u8]) -> bool {
    if !is_valid_signature_encoding(vch_sig) {
        return false;
    }
    let der = &vch_sig[..vch_sig.len() - 1];
    let Ok(mut sig) = Signature::from_der(der) else {
        return false;
    };
    let original = sig;
    sig.normalize_s();
    sig == original
}

fn is_defined_hashtype_signature(vch_sig: &[u8]) -> bool {
    if vch_sig.is_empty() {
        return false;
    }
    let hash_type = (*vch_sig.last().unwrap() as u32) & !SIGHASH_ANYONECANPAY;
    (SIGHASH_ALL..=SIGHASH_SINGLE).contains(&hash_type)
}

fn check_signature_encoding(vch_sig: &[u8], flags: ScriptFlags) -> Result<(), ScriptError> {
    if vch_sig.is_empty() {
        return Ok(());
    }
    if !is_valid_signature_encoding(vch_sig) {
        return Err(ScriptError::SigEncoding);
    }
    if (flags & SCRIPT_VERIFY_LOW_S) != 0 && !is_low_der_signature(vch_sig) {
        return Err(ScriptError::SigEncoding);
    }
    if (flags & SCRIPT_VERIFY_STRICTENC) != 0 && !is_defined_hashtype_signature(vch_sig) {
        return Err(ScriptError::SigHashType);
    }
    Ok(())
}

fn is_compressed_or_uncompressed_pubkey(pubkey: &[u8]) -> bool {
    if pubkey.len() < 33 {
        return false;
    }
    match pubkey[0] {
        0x04 => pubkey.len() == 65,
        0x02 | 0x03 => pubkey.len() == 33,
        _ => false,
    }
}

fn check_pubkey_encoding(vch_pubkey: &[u8], flags: ScriptFlags) -> Result<(), ScriptError> {
    if (flags & SCRIPT_VERIFY_STRICTENC) != 0 && !is_compressed_or_uncompressed_pubkey(vch_pubkey) {
        return Err(ScriptError::PubkeyEncoding);
    }
    Ok(())
}

#[inline]
fn bool_to_vec(value: bool) -> Vec<u8> {
    if value {
        vec![1]
    } else {
        Vec::new()
    }
}

#[inline]
fn cast_to_bool(data: &[u8]) -> bool {
    for (index, &byte) in data.iter().enumerate() {
        if byte != 0 {
            return !(index == data.len() - 1 && byte == 0x80);
        }
    }
    false
}

#[inline]
pub fn is_p2sh(script_pubkey: &[u8]) -> bool {
    script_pubkey.len() == 23
        && script_pubkey[0] == OP_HASH160
        && script_pubkey[1] == 0x14
        && script_pubkey[22] == OP_EQUAL
}

/// Matches C++ `CScript::IsUnspendable()` (`script.h:590`):
/// outputs beginning with `OP_RETURN` or exceeding `MAX_SCRIPT_SIZE` can never
/// be spent and are pruned immediately when entering the UTXO set.
#[inline]
pub fn is_unspendable(script: &[u8]) -> bool {
    (!script.is_empty() && script[0] == OP_RETURN) || script.len() > MAX_SCRIPT_SIZE
}

fn decode_script_num(
    vch: &[u8],
    f_require_minimal: bool,
    max_num_size: usize,
) -> Result<i64, ScriptError> {
    if vch.len() > max_num_size {
        return Err(ScriptError::ScriptError("script number overflow"));
    }
    if f_require_minimal && !vch.is_empty() {
        let last = vch[vch.len() - 1];
        if (last & 0x7f) == 0 && (vch.len() <= 1 || (vch[vch.len() - 2] & 0x80) == 0) {
            return Err(ScriptError::MinimalData);
        }
    }
    if vch.is_empty() {
        return Ok(0);
    }
    let mut result: u64 = 0;
    for (i, &byte) in vch.iter().enumerate() {
        result |= (byte as u64) << (8 * i);
    }
    if (vch[vch.len() - 1] & 0x80) != 0 {
        let sign_bit = 0x80u64 << (8 * (vch.len() - 1));
        return Ok(-((result & !sign_bit) as i64));
    }
    Ok(result as i64)
}

fn encode_script_num(value: i64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    let neg = value < 0;
    let mut absvalue = value.unsigned_abs();
    let mut out = Vec::with_capacity(9);
    while absvalue > 0 {
        out.push((absvalue & 0xff) as u8);
        absvalue >>= 8;
    }
    if (out[out.len() - 1] & 0x80) != 0 {
        out.push(if neg { 0x80 } else { 0x00 });
    } else if neg {
        let last = out.len() - 1;
        out[last] |= 0x80;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_push_only_includes_op_reserved_and_rejects_truncated_pushdata() {
        assert!(is_push_only(&[OP_0, OP_1NEGATE, OP_RESERVED, OP_1, OP_16]));
        assert!(!is_push_only(&[OP_NOP]));
        assert!(!is_push_only(&[OP_PUSHDATA1]));
        assert!(!is_push_only(&[OP_PUSHDATA2, 0x01]));
        assert!(!is_push_only(&[OP_PUSHDATA4, 0x01, 0x00, 0x00]));
    }

    #[test]
    fn p2sh_sigop_count_parses_redeem_script_accurately() {
        // 2-of-3 multisig redeem script
        let redeem = vec![OP_1 + 1, 0x01, 0x01, 0x01, 0x02, 0x01, 0x03, OP_1 + 2, OP_CHECKMULTISIG];
        let hash = Ripemd160::digest(sha256(&redeem));
        let mut spk = vec![OP_HASH160, 0x14];
        spk.extend_from_slice(&hash);
        spk.push(OP_EQUAL);

        let mut script_sig = vec![OP_0, redeem.len() as u8];
        script_sig.extend_from_slice(&redeem);

        assert_eq!(p2sh_sigop_count(&spk, &script_sig), 3);
    }
}
