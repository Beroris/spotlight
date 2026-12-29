use rand::Rng;
use rand_distr::Alphanumeric;
use vergen_gitcl::{BuildBuilder, Emitter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let build = BuildBuilder::default()
        .build_date(true) // outputs 'VERGEN_BUILD_DATE'
        .build()?;

    Emitter::default()
        .add_instructions(&build)?
        .emit()
        .expect("Unable to generate the cargo keys!");
    // SPOTLIGHT: this is part of the version told to Spotify. Built within Spotlight's repository
    // it would be Spotlight's commit. This is what the crate from crates.io says, which has none.
    for commit in ["VERGEN_GIT_SHA", "VERGEN_GIT_COMMIT_DATE"] {
        println!("cargo:rustc-env={commit}=VERGEN_IDEMPOTENT_OUTPUT");
    }
    let build_id = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(val) => val,
        Err(_) => rand::rng()
            .sample_iter(Alphanumeric)
            .take(8)
            .map(char::from)
            .collect(),
    };

    println!("cargo:rustc-env=LIBRESPOT_BUILD_ID={build_id}");
    Ok(())
}
