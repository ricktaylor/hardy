fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `proto/google/rpc/status.proto` is vendored for protoc to resolve the
    // import; `extern_path` maps the package onto `tonic_types::pb`, so no
    // second `google.rpc.Status` is generated.
    tonic_prost_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .extern_path(".google.rpc", "::tonic_types::pb")
        .compile_protos(&["tvr.proto"], &[".", "proto"])?;
    Ok(())
}
