// Port of src/main/streaming/pairing.test.ts.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use super::pairing::{
    create_pin_pairing, hash_token, new_pin, new_token, pairing_proof, token_matches,
    PairingLockedError, PinPairing, PinPairingOptions, PinVerifyResult,
};

fn fp() -> String {
    "ab".repeat(32)
}

fn setup() -> (Arc<AtomicI64>, PinPairing) {
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let t = clock.clone();
    let pairing = create_pin_pairing(PinPairingOptions {
        now: Some(Arc::new(move || t.load(Ordering::SeqCst))),
        random_pin: Some(Arc::new(|| "0420".to_string())),
        ..Default::default()
    });
    (clock, pairing)
}

fn advance(clock: &AtomicI64, ms: i64) {
    clock.fetch_add(ms, Ordering::SeqCst);
}

fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// --- pairing proof ---

#[test]
fn is_an_hmac_of_the_fingerprint_and_client_id_keyed_by_the_pin() {
    let fp = fp();
    let a = pairing_proof("1234", &fp, "client-1");
    assert!(is_hash(&a));
    assert_eq!(pairing_proof("1234", &fp.to_uppercase(), "client-1"), a);
    assert_ne!(pairing_proof("1235", &fp, "client-1"), a);
    assert_ne!(pairing_proof("1234", &"cd".repeat(32), "client-1"), a);
    assert_ne!(pairing_proof("1234", &fp, "client-2"), a);
}

#[test]
fn makes_4_digit_pins() {
    for _ in 0..200 {
        let pin = new_pin();
        assert!(
            pin.len() == 4 && pin.bytes().all(|b| b.is_ascii_digit()),
            "{pin}"
        );
    }
}

// --- createPinPairing ---

#[test]
fn accepts_the_right_proof_once_and_keeps_the_pin_readable_for_moonlight() {
    let fp = fp();
    let (clock, pairing) = setup();
    assert_eq!(
        pairing.verify(&pairing_proof("0420", &fp, "c"), &fp, "c", None),
        PinVerifyResult::None
    );
    let shown = pairing.start().unwrap();
    assert_eq!(shown.pin, "0420");
    assert_eq!(shown.expires_at, clock.load(Ordering::SeqCst) + 5 * 60_000);
    assert_eq!(pairing.current().unwrap().pin, "0420");
    let proof = pairing_proof(&shown.pin, &fp, "c");
    assert_eq!(pairing.verify(&proof, &fp, "c", None), PinVerifyResult::Ok);
    assert_eq!(pairing.current(), None);
    assert_eq!(
        pairing.verify(&proof, &fp, "c", None),
        PinVerifyResult::None
    );
    assert_eq!(pairing.last_pin().as_deref(), Some("0420"));
    advance(&clock, 2 * 60_000);
    assert_eq!(pairing.last_pin(), None);
}

#[test]
fn refuses_a_proof_made_for_another_certificate_or_client() {
    let fp = fp();
    let (_clock, pairing) = setup();
    pairing.start().unwrap();
    assert_eq!(
        pairing.verify(
            &pairing_proof("0420", &"cd".repeat(32), "c"),
            &fp,
            "c",
            None
        ),
        PinVerifyResult::Wrong
    );
    assert_eq!(
        pairing.verify(&pairing_proof("0420", &fp, "other"), &fp, "c", None),
        PinVerifyResult::Wrong
    );
    assert_eq!(
        pairing.verify("not hex", &fp, "c", None),
        PinVerifyResult::Wrong
    );
}

#[test]
fn expires_the_pin() {
    let fp = fp();
    let (clock, pairing) = setup();
    pairing.start().unwrap();
    advance(&clock, 5 * 60_000);
    assert_eq!(
        pairing.verify(&pairing_proof("0420", &fp, "c"), &fp, "c", None),
        PinVerifyResult::Expired
    );
    assert_eq!(pairing.current(), None);
}

#[test]
fn locks_out_an_address_after_five_wrong_pins_without_locking_anyone_else_out() {
    let fp = fp();
    let (clock, pairing) = setup();
    pairing.start().unwrap();
    let bad = pairing_proof("9999", &fp, "c");
    let good = pairing_proof("0420", &fp, "c");
    for _ in 0..5 {
        assert_eq!(
            pairing.verify(&bad, &fp, "c", Some("203.0.113.9")),
            PinVerifyResult::Wrong
        );
    }
    // Even the right PIN is refused from there now...
    assert_eq!(
        pairing.verify(&good, &fp, "c", Some("203.0.113.9")),
        PinVerifyResult::Locked
    );
    // ...but pairing stays open for everyone else, with the same PIN.
    assert_eq!(pairing.locked_until(), None);
    assert_eq!(pairing.current().unwrap().pin, "0420");
    assert_eq!(
        pairing.verify(&good, &fp, "c", Some("192.168.1.20")),
        PinVerifyResult::Ok
    );
    // The address's lock ends after ten minutes.
    pairing.start().unwrap();
    advance(&clock, 10 * 60_000);
    pairing.start().unwrap();
    assert_eq!(
        pairing.verify(&good, &fp, "c", Some("203.0.113.9")),
        PinVerifyResult::Ok
    );
}

#[test]
fn locks_for_everyone_after_twenty_wrong_pins_in_all_for_ten_minutes_and_drops_the_pin() {
    let fp = fp();
    let (clock, pairing) = setup();
    pairing.start().unwrap();
    let bad = pairing_proof("9999", &fp, "c");
    let good = pairing_proof("0420", &fp, "c");
    for i in 0..19 {
        assert_eq!(
            pairing.verify(&bad, &fp, "c", Some(&format!("198.51.100.{}", i / 4))),
            PinVerifyResult::Wrong
        );
    }
    assert_eq!(pairing.locked_until(), None);
    assert_eq!(
        pairing.verify(&bad, &fp, "c", Some("198.51.100.9")),
        PinVerifyResult::Wrong
    );
    let until = clock.load(Ordering::SeqCst) + 10 * 60_000;
    assert_eq!(pairing.locked_until(), Some(until));
    assert_eq!(
        pairing.verify(&good, &fp, "c", Some("192.168.1.20")),
        PinVerifyResult::Locked
    );
    assert_eq!(pairing.current(), None);
    let refused: PairingLockedError = pairing.start().unwrap_err();
    assert_eq!(refused.until, until);
    advance(&clock, 10 * 60_000);
    assert_eq!(pairing.locked_until(), None);
    pairing.start().unwrap();
    // The counts started over with the lock's end.
    for _ in 0..4 {
        pairing.verify(&bad, &fp, "c", Some("198.51.100.0"));
    }
    assert_eq!(pairing.locked_until(), None);
    assert_eq!(
        pairing.verify(&good, &fp, "c", Some("198.51.100.0")),
        PinVerifyResult::Ok
    );
}

#[test]
fn cancel_ends_the_pairing_window() {
    let fp = fp();
    let (_clock, pairing) = setup();
    pairing.start().unwrap();
    pairing.cancel();
    assert_eq!(
        pairing.verify(&pairing_proof("0420", &fp, "c"), &fp, "c", None),
        PinVerifyResult::None
    );
}

// --- tokens ---

#[test]
fn stores_only_a_hash_and_compares_it() {
    let token = new_token();
    assert!(
        token.len() == 43
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "{token}"
    );
    let hash = hash_token(&token);
    assert!(is_hash(&hash));
    assert!(token_matches(&token, &hash));
    assert!(!token_matches(&new_token(), &hash));
    assert!(!token_matches("", &hash));
    assert!(!token_matches(&token, "zz"));
}
