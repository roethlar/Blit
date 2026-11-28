use protoc_bin_vendored::protoc_bin_path;
use std::path::PathBuf;

mod build_identity;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let protoc_path = protoc_bin_path()?;
    std::env::set_var("PROTOC", protoc_path);

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let proto_dir = manifest_dir.join("proto");
    let proto_file = proto_dir.join("blit.proto");

    println!("cargo:rerun-if-changed={}", proto_file.display());
    let build_sha = build_identity::git_build_suffix(&manifest_dir)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    println!("cargo:rustc-env=BLIT_GIT_SHA={build_sha}");

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        // cr-r49-1: the closing summary of a delegated run is the largest
        // frame of its progress stream by far, and comes once — it rides
        // boxed, so every other frame does not carry its size.
        .boxed(".blit.v2.DelegatedPullProgress.payload.summary")
        // TREE_FIDELITY slice 3 (mend 1): the session's opening is the
        // largest of its frames by far — its filter holds every list a run
        // can be given — and comes once; it rides boxed, so every other
        // frame does not carry its size (tests/stack_budget.rs).
        .boxed(".blit.v2.TransferFrame.frame.open")
        // And its closing summary, which carries every list of what failed,
        // comes once as well.
        .boxed(".blit.v2.TransferFrame.frame.summary")
        // TREE_FIDELITY slice 5: what a link's entry holds rides boxed — every
        // other entry, a file's, holds none, and a header is in every frame
        // that names an entry (tests/stack_budget.rs).
        .boxed(".blit.v2.FileHeader.link")
        .compile_protos(&[proto_file.as_path()], &[proto_dir.as_path()])?;
    Ok(())
}
