//! Pre-publication check using the same pinned trust root and signer policies as Hya.
use hya_bundle_trust::bundle_trust::{OfficialPolicy, cached_bundle_verifier};
use sha2::{Digest, Sha256};
use std::{env, error::Error, fs, io, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let kind = args.next().ok_or("expected proof kind")?;
    let policy = match kind.as_str() {
        "historical" => OfficialPolicy::hya_official_bundles(),
        "release" => OfficialPolicy::hya_bundle_release(),
        "advisories" => OfficialPolicy::hya_official_advisories(),
        _ => return Err("unknown proof kind".into()),
    };
    let expected = args.next().ok_or("expected tag or -")?;
    let (verifier, _) = cached_bundle_verifier(None)?;
    let mut count = 0;
    for path in args {
        let mut sha = Sha256::new();
        io::copy(&mut fs::File::open(&path)?, &mut sha)?;
        let digest = sha.finalize();
        let proof = fs::read_to_string(format!("{path}.sigstore.json"))?;
        let provenance = verifier.verify_artifact_bundle(digest.into(), &proof, &policy)?;
        if expected != "-"
            && provenance.extensions.source_repository_ref.as_deref()
                != Some(format!("refs/tags/{expected}").as_str())
        {
            return Err(format!("unexpected signer ref for {path}").into());
        }
        if kind == "historical" {
            if provenance.extensions.source_repository_uri.as_deref()
                != Some("https://github.com/chrono-foundry/hya-bundles")
            {
                return Err(format!("not a historical proof: {path}").into());
            }
            let file = Path::new(&path).file_stem().ok_or("expected an archive")?;
            if file != format!("{:x}", digest).as_str() {
                return Err(format!("historical asset digest mismatch: {path}").into());
            }
        }
        count += 1;
    }
    if count == 0 {
        return Err("no assets to verify".into());
    }
    println!("verified {count} {kind} signatures");
    Ok(())
}
