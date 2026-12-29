//! AppleCredentialManager (ACM) stand-in for a device with no passcode set.
//!
//! handles `ACMKernelControl` (`DRCS` magic) commands for LocalAuthentication,
//! `coreauthd`, and `securityd` (`ACMContextCreate`, `ContextDelete`,
//! `ContextCreateWithExternalForm`, `GetEnvironmentVariable`, `ContextGetData`,
//! `ContextVerifyPolicy`, `ContextVerifyAclConstraint[ForOperation]`, `SEPControl`).

pub const K_HEADER_SIZE: usize = 8;
pub const K_CONTEXT_ID_SIZE: usize = 16;
pub const K_PREFIX_SIZE: usize = K_HEADER_SIZE + K_CONTEXT_ID_SIZE;
pub const K_RATCHET_STATE_SIZE: u32 = 0x200;

/// Unsatisfied passcode requirement (`LAErrorPasscodeNotSet`).
pub const K_UNSATISFIED_PASSCODE: [u32; 6] = [0, 1, 1, 1, 4, 0];
/// Satisfied empty-flag `SecAccessControl` constraint (DER BOOLEAN true).
pub const K_SATISFIED_EMPTY: [u32; 5] = [1, 6, 2, 1, 0];
/// Unsatisfied denied constraint (DER BOOLEAN false).
pub const K_UNSATISFIED_EMPTY: [u32; 5] = [0, 6, 1, 1, 0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclVerdict {
    Invalid,
    Satisfied,
    UnsatisfiedPasscode,
    UnsatisfiedDenied,
}

pub fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

pub fn external_form_request(req: &[u8]) -> Option<bool> {
    if req.len() != K_PREFIX_SIZE {
        return None;
    }
    let non_zero = req[K_HEADER_SIZE..K_PREFIX_SIZE]
        .iter()
        .fold(0u8, |acc, &b| acc | b)
        != 0;
    Some(non_zero)
}

fn exact_der_tlv(data: &[u8], expected_tag: u8) -> bool {
    if data.len() < 2 || data[0] != expected_tag {
        return false;
    }
    let mut off = 2usize;
    let mut body = data[1] as usize;
    if (body & 0x80) != 0 {
        let n = body & 0x7f;
        if n == 0 || n > 4 || data.len() < 2 + n || data[2] == 0 {
            return false;
        }
        body = 0;
        for i in 0..n {
            body = (body << 8) | (data[2 + i] as usize);
        }
        if body < 0x80 {
            return false;
        }
        off = 2 + n;
    }
    data.len() - off == body
}

pub fn verify_acl_constraint(req: &[u8], has_operation: bool) -> AclVerdict {
    if req.len() < K_PREFIX_SIZE {
        return AclVerdict::Invalid;
    }
    let mut at = K_PREFIX_SIZE;
    let read_u32 = |at: &mut usize| -> Option<u32> {
        if req.len() - *at < 4 {
            return None;
        }
        let v = u32::from_le_bytes(req[*at..*at + 4].try_into().ok()?);
        *at += 4;
        Some(v)
    };

    let Some(constraint_len) = read_u32(&mut at) else {
        return AclVerdict::Invalid;
    };
    let constraint_len = constraint_len as usize;
    if constraint_len == 0 || constraint_len > req.len() - at {
        return AclVerdict::Invalid;
    }
    let constraint = &req[at..at + constraint_len];
    at += constraint_len;

    if has_operation {
        let Some(op_len) = read_u32(&mut at) else {
            return AclVerdict::Invalid;
        };
        let op_len = op_len as usize;
        if op_len > req.len() - at {
            return AclVerdict::Invalid;
        }
        at += op_len;
    }

    if req.len() - at < 5 {
        return AclVerdict::Invalid;
    }
    at += 5; // preflight (1) + max_global_cred_age (4)

    let Some(params) = read_u32(&mut at) else {
        return AclVerdict::Invalid;
    };
    for _ in 0..params {
        let Some(_ty) = read_u32(&mut at) else {
            return AclVerdict::Invalid;
        };
        let Some(bytes) = read_u32(&mut at) else {
            return AclVerdict::Invalid;
        };
        let bytes = bytes as usize;
        if bytes > req.len() - at {
            return AclVerdict::Invalid;
        }
        at += bytes;
    }
    if at != req.len() {
        return AclVerdict::Invalid;
    }

    if constraint_len == 3 && constraint[0] == 0x01 && constraint[1] == 0x01 {
        return match constraint[2] {
            0xff | 0x01 => AclVerdict::Satisfied,
            0x00 => AclVerdict::UnsatisfiedDenied,
            _ => AclVerdict::Invalid,
        };
    }
    if exact_der_tlv(constraint, 0x31) {
        return AclVerdict::UnsatisfiedPasscode;
    }
    AclVerdict::Invalid
}

pub fn device_owner_policy(req: &[u8]) -> bool {
    const PREFIX: &[u8] = b"DeviceOwnerAuthentication";
    if req.len() <= K_PREFIX_SIZE {
        return false;
    }
    let tail = &req[K_PREFIX_SIZE..];
    tail.contains(&0) && tail.starts_with(PREFIX)
}

pub fn absent_env_variable(req: &[u8]) -> bool {
    if req.len() < K_HEADER_SIZE + 4 {
        return false;
    }
    let id = u32::from_le_bytes(req[K_HEADER_SIZE..K_HEADER_SIZE + 4].try_into().unwrap());
    id == 16 || id == 20
}

pub fn sep_control(req: &[u8]) -> Option<u32> {
    if req.len() < K_PREFIX_SIZE {
        return None;
    }
    let mut at = K_PREFIX_SIZE;
    let read_u32 = |at: &mut usize| -> Option<u32> {
        if req.len() - *at < 4 {
            return None;
        }
        let v = u32::from_le_bytes(req[*at..*at + 4].try_into().ok()?);
        *at += 4;
        Some(v)
    };
    let params = read_u32(&mut at)?;
    for _ in 0..params {
        let _ty = read_u32(&mut at)?;
        let bytes = read_u32(&mut at)? as usize;
        if bytes > req.len() - at {
            return None;
        }
        at += bytes;
    }
    let input_len = read_u32(&mut at)? as usize;
    if input_len > req.len() - at {
        return None;
    }
    let mut length = 0u32;
    if input_len == 12 {
        let code = read_u32(&mut at)?;
        let op = read_u32(&mut at)?;
        if code == 1 && op == 2 {
            length = K_RATCHET_STATE_SIZE;
        }
    }
    Some(length)
}

const K_IO_RETURN_BAD_ARGUMENT: i32 = -536870206; // 0xe00002c2
const K_IO_RETURN_UNSUPPORTED: i32 = -536870201;  // 0xe00002c7
const K_IO_RETURN_NO_SPACE: i32 = -536870198;     // 0xe00002ca
const K_IO_RETURN_NOT_FOUND: i32 = -536870160;    // 0xe00002f0
const K_IO_RETURN_NO_RESOURCES: i32 = -536870210; // 0xe00002be

fn fill_random_bytes(dst: &mut [u8]) -> bool {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(dst).is_ok() {
            return true;
        }
    }
    false
}

/// Dispatch an `AppleCredentialManager` selector 0 `'DRCS'` command.
pub fn handle_drcs(inband: &[u8], out_cap: usize) -> Result<Vec<u8>, i32> {
    if inband.len() < 8 || &inband[0..4] != b"DRCS" {
        return Err(K_IO_RETURN_UNSUPPORTED);
    }
    let cmd = inband[4];
    match cmd {
        // ACMContextCreate (0x24; 0x34 with flags): 16-byte random id + 1 flag + 4 zero bytes.
        0x24 | 0x34 => {
            if out_cap < 21 {
                return Err(K_IO_RETURN_BAD_ARGUMENT);
            }
            let mut out = vec![0u8; 21];
            if !fill_random_bytes(&mut out[0..16]) {
                return Err(K_IO_RETURN_NO_RESOURCES);
            }
            Ok(out)
        }
        // ContextDelete, ContextAddCredentialWithScope, RemoveCredentialsBy..., ContextGetExternalForm.
        0x02 | 0x05 | 0x06 | 0x09 | 0x13 => Ok(Vec::new()),
        // ContextCreateWithExternalForm (0x12 -> 5 bytes, 0x25 -> 9 bytes).
        0x12 | 0x25 => {
            let Some(non_zero) = external_form_request(inband) else {
                return Err(K_IO_RETURN_BAD_ARGUMENT);
            };
            let need = if cmd == 0x25 { 9 } else { 5 };
            if out_cap < need {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            let mut out = vec![0u8; need];
            let valid: u32 = if non_zero { 1 } else { 0 };
            out[0..4].copy_from_slice(&valid.to_le_bytes());
            if need == 9 && non_zero {
                out[5..9].copy_from_slice(&1u32.to_le_bytes());
            }
            Ok(out)
        }
        // GetEnvironmentVariable (0x19).
        0x19 => {
            if absent_env_variable(inband) {
                return Err(K_IO_RETURN_NOT_FOUND);
            }
            if out_cap < 4 {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            Ok(vec![0u8; 4])
        }
        // ContextGetData (0x29).
        0x29 => {
            if out_cap < 4 {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            Ok(vec![0u8; 4])
        }
        // ContextVerifyPolicy (0x03).
        0x03 => {
            if !device_owner_policy(inband) {
                return Err(K_IO_RETURN_UNSUPPORTED);
            }
            let reply = words_to_bytes(&K_UNSATISFIED_PASSCODE);
            if out_cap < reply.len() {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            Ok(reply)
        }
        // ContextVerifyAclConstraint (0x0b) / ForOperation (0x20).
        0x0b | 0x20 => {
            let verdict = verify_acl_constraint(inband, cmd == 0x20);
            let reply = match verdict {
                AclVerdict::Invalid => return Err(K_IO_RETURN_BAD_ARGUMENT),
                AclVerdict::Satisfied => words_to_bytes(&K_SATISFIED_EMPTY),
                AclVerdict::UnsatisfiedDenied => words_to_bytes(&K_UNSATISFIED_EMPTY),
                AclVerdict::UnsatisfiedPasscode => words_to_bytes(&K_UNSATISFIED_PASSCODE),
            };
            if out_cap < reply.len() {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            Ok(reply)
        }
        // SEPControl (0x33): u32 length + `length` zero bytes.
        0x33 => {
            let Some(length) = sep_control(inband) else {
                return Err(K_IO_RETURN_BAD_ARGUMENT);
            };
            let need = 4 + length as usize;
            if out_cap < need {
                return Err(K_IO_RETURN_NO_SPACE);
            }
            let mut out = vec![0u8; need];
            out[0..4].copy_from_slice(&length.to_le_bytes());
            Ok(out)
        }
        _ => Err(K_IO_RETURN_UNSUPPORTED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drcs_context_create_and_external_form() {
        let req = [b'D', b'R', b'C', b'S', 0x24, 0, 0, 2];
        let ctx = handle_drcs(&req, 21).expect("ACMContextCreate");
        assert_eq!(ctx.len(), 21);
        assert!(ctx[0..16].iter().any(|&b| b != 0));

        let mut ext_req = vec![b'D', b'R', b'C', b'S', 0x25, 0, 0, 2];
        ext_req.extend_from_slice(&ctx[0..16]);
        let ext = handle_drcs(&ext_req, 16).expect("ContextCreateWithExternalForm");
        assert_eq!(ext.len(), 9);
        assert_eq!(u32::from_le_bytes(ext[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(ext[5..9].try_into().unwrap()), 1);
    }

    #[test]
    fn acl_bool_true_and_false() {
        let mut req = vec![0u8; K_PREFIX_SIZE];
        req.extend_from_slice(&3u32.to_le_bytes());
        req.extend_from_slice(&[0x01, 0x01, 0xff]);
        req.extend_from_slice(&[0u8; 5]); // preflight + age
        req.extend_from_slice(&0u32.to_le_bytes()); // params
        assert_eq!(verify_acl_constraint(&req, false), AclVerdict::Satisfied);

        req[K_PREFIX_SIZE + 6] = 0x00;
        assert_eq!(verify_acl_constraint(&req, false), AclVerdict::UnsatisfiedDenied);
    }

    #[test]
    fn sep_control_ratchet_status() {
        let mut req = vec![0u8; K_PREFIX_SIZE];
        req.extend_from_slice(&0u32.to_le_bytes()); // params = 0
        req.extend_from_slice(&12u32.to_le_bytes()); // input_len = 12
        req.extend_from_slice(&1u32.to_le_bytes()); // code = 1
        req.extend_from_slice(&2u32.to_le_bytes()); // op = 2
        req.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(sep_control(&req), Some(K_RATCHET_STATE_SIZE));
    }
}
