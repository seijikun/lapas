fn main() {
	// SAFETY: build scripts are single threaded.
	unsafe { std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path().unwrap()) };
	tonic_prost_build::configure()
		.build_client(std::env::var_os("CARGO_FEATURE_CLIENT").is_some())
		.build_server(std::env::var_os("CARGO_FEATURE_SERVER").is_some())
		.compile_protos(&["proto/lapas.proto"], &["proto"])
		.unwrap();
}
