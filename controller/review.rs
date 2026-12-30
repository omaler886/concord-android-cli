//! Exact, fail-closed approval for an inspected upstream protected-path delta.
use std::{
    env,
    io::{self, Read},
    process::ExitCode,
};

const BASE: &str = "7305c410cbba7d09e75aef7f9e74c8cf85f375c3";
const TIP: &str = "6c554b4ef528eab5ab246ccfeb2dd3ad6b50b517";
const DELTA: &str = concat!(
    ":100644 100644 5c262d5557a5f60d12a6661aa87ab05f88d6bf8c f8c8d13fc6d344f6332a71ecb0949be8948a18e8 M\0.gitattributes\0",
    ":100644 000000 0f4c660acc0b2bbf30c41e960de000933630ce34 0000000000000000000000000000000000000000 D\0.github/actions/go/action.yml\0",
    ":100644 100644 8412fb8c4be4b009994ca8ef8697f05d96cf708b 14b190f63fd003724cfcb6c9f5b43c5161065daf M\0.github/workflows/ci.yaml\0",
    ":100644 100644 d2a6e6f555c12f0a0a321f40188a51098998448f de0befbcefc7867063914687870ab22b0e20f16d M\0.github/workflows/platforms.yaml\0",
    ":100644 100644 98a33d56ec6c981c435194b78fde0626a9381e3b feb9b7711b79f75302b2307af5ec34476be2c876 M\0.github/workflows/release.yaml\0",
);

fn approved(base: &str, tip: &str, delta: &[u8]) -> bool {
    base == BASE && tip == TIP && delta == DELTA.as_bytes()
}

fn run() -> io::Result<bool> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 2 {
        return Ok(false);
    }
    let mut delta = Vec::new();
    io::stdin().take(16_385).read_to_end(&mut delta)?;
    if !approved(&args[0], &args[1], &delta) {
        return Ok(false);
    }
    println!("approved {} {}", args[0], args[1]);
    Ok(true)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) | Err(_) => {
            eprintln!("protected upstream change requires exact version and blob review");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approves_only_the_reviewed_transition() {
        assert!(approved(BASE, TIP, DELTA.as_bytes()));
        for (base, tip) in [(TIP, BASE), (BASE, BASE), ("", TIP), (BASE, "HEAD")] {
            assert!(!approved(base, tip, DELTA.as_bytes()));
        }
        assert!(!approved(BASE, &format!("{TIP}0"), DELTA.as_bytes()));
    }

    #[test]
    fn rejects_every_mutated_mode_blob_status_and_path_byte() {
        for index in 0..DELTA.len() {
            let mut changed = DELTA.as_bytes().to_vec();
            changed[index] ^= 1;
            assert!(!approved(BASE, TIP, &changed), "accepted mutation {index}");
        }
        assert!(!approved(BASE, TIP, b""));
        assert!(!approved(BASE, TIP, &DELTA.as_bytes()[..DELTA.len() - 1]));
        assert!(!approved(
            BASE,
            TIP,
            format!("{DELTA}unexpected\0").as_bytes()
        ));
    }

    #[test]
    fn production_promotion_remains_held_pending_device_acceptance() {
        let workflow = include_str!("../.github/workflows/paired.yml");
        assert!(workflow.contains("  publish:\n    # Hold all production refs and Releases until the Android acceptance matrix is complete.\n    if: ${{ false }}\n"));
    }
}
