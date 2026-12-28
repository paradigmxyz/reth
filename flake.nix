{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/26.11";
    utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      utils,
      crane,
      fenix,
      ...
    }:
    utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };

        # A useful helper for folding a list of `prevSet -> newSet` functions
        # into an attribute set.
        composeAttrOverrides = defaultAttrs: overrides: builtins.foldl'
            (acc: f: acc // (f acc)) defaultAttrs overrides;

        cargoTarget = pkgs.stdenv.hostPlatform.rust.rustcTargetSpec;
        cargoTargetEnvVar = builtins.replaceStrings ["-"] ["_"]
            (pkgs.lib.toUpper cargoTarget);

        cargoTOML = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        packageVersion = cargoTOML.workspace.package.version;

        rustStable = fenix.packages.${system}.stable.withComponents [
          "cargo" "rustc" "rust-src" "clippy"
        ];

        rustNightly = fenix.packages.${system}.latest;

        craneLib = (crane.mkLib pkgs).overrideToolchain rustStable;

        llvm23 = pkgs.llvmPackages_23;

        nativeBuildInputs = [
          pkgs.cmake
          pkgs.pkg-config
          pkgs.libgit2
          pkgs.m4
          pkgs.perl
        ];

        buildInputs = [
          pkgs.libffi
          pkgs.libxml2
          pkgs.ncurses
          pkgs.zlib
        ];

        withClang = prev: {
          buildInputs = prev.buildInputs or [] ++ [
            pkgs.clang
          ];
          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };

        withLlvm23 = prev: {
          nativeBuildInputs = prev.nativeBuildInputs or [] ++ [
            llvm23.llvm.dev
          ];
          buildInputs = prev.buildInputs or [] ++ [
            llvm23.llvm.lib
          ];
          LLVM_SYS_231_PREFIX = "${llvm23.llvm.dev}";
        };

        withLlvm23DevShell = prev: (withLlvm23 prev) // {
          packages = prev.packages or [] ++ [
            llvm23.llvm.dev
            llvm23.llvm.lib
          ];
        };

        withMaxPerf = prev: {
          cargoBuildCommand = "cargo build --profile=maxperf";
          RUSTFLAGS = prev.RUSTFLAGS or [] ++ [
            "-Ctarget-cpu=native"
          ];
        };

        withMold = prev: {
          buildInputs = prev.buildInputs or [] ++ [
            pkgs.mold
          ];
          "CARGO_TARGET_${cargoTargetEnvVar}_LINKER" = "${pkgs.llvmPackages.clangUseLLVM}/bin/clang";
          RUSTFLAGS = prev.RUSTFLAGS or [] ++ [
            "-Clink-arg=-fuse-ld=${pkgs.mold}/bin/mold"
          ];
        };

        withVergenBypass = prev: {
          preBuild = ''
            export VERGEN_IDEMPOTENT=0
            export VERGEN_GIT_SHA=${self.rev or self.dirtyRev}
            export VERGEN_GIT_DIRTY=${if self ? rev then "false" else "true"}
            export VERGEN_GIT_DESCRIBE=${self.shortRev or self.dirtyRev} 
          '';
        };

        mkReth = overrides: craneLib.buildPackage (composeAttrOverrides {
          pname = "reth";
          version = packageVersion;
          src = ./.;
          inherit nativeBuildInputs buildInputs;
          doCheck = false;
        } overrides);

      in
      {
        packages = rec {

          reth = mkReth ([
            withClang
            withLlvm23
            withMaxPerf
            withVergenBypass
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            withMold
          ]);

          default = reth;
        };

        devShell = let
          overrides = [
            withClang
            withLlvm23DevShell
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            withMold
          ];
        in craneLib.devShell (composeAttrOverrides {
          packages = nativeBuildInputs ++ [
            rustNightly.rust-analyzer
            rustNightly.rustfmt
            pkgs.cargo-nextest
          ];

          # Remove the hardening added by nix to fix jmalloc compilation error.
          # More info: https://github.com/tikv/jemallocator/issues/108
          hardeningDisable = [ "fortify" ];

        } overrides);
      }
    );
}
