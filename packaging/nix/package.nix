# Tern for Nix: `nix build github:sebastka/tern`, or
# `nix profile install github:sebastka/tern`.
{
  lib,
  stdenv,
  rustPlatform,
  cargo,
  rustc,
  cmake,
  ninja,
  pkg-config,
  corrosion,
  qt6,
  libcanberra,
  gnupg,
  zstd,
}:

let
  root = ../..;

  # The third-party crates, compiled on their own from the manifests alone, so that they are built again only when a
  # manifest, Cargo.lock or nixpkgs changes (and not with every commit). Same derivation as Tern, so the compiler,
  # flags, environment and paths (/build/source) are the same and cargo accepts the result as its own.
  cargoArtifacts = tern.overrideAttrs (_: {
    pname = "tern-cargo-artifacts";
    version = "0";
    src = lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions [
        (root + "/Cargo.toml")
        (root + "/Cargo.lock")
        (root + "/CMakeLists.txt")
        (lib.fileset.fileFilter (file: file.name == "Cargo.toml") (root + "/crates"))
      ];
    };
    # Empty crates, and no Qt frontend.
    postPatch = ''
      for crate in crates/*/; do
        mkdir -p "$crate/src"
        touch "$crate/src/lib.rs"
      done
      echo 'fn main() {}' > crates/tern-ffi/build.rs
      substituteInPlace CMakeLists.txt --replace-fail 'add_subdirectory(frontends/qt)' ""
    '';
    preConfigure = "";
    ninjaFlags = [ "cargo-build_tern_ffi" ];
    # Without the empty crates themselves: sources from the Nix store are dated 1970, so cargo would take them for
    # up to date.
    installPhase = ''
      runHook preInstall
      find cargo -depth \( -name 'tern-*' -o -name 'tern_*' -o -name 'libtern_*' \) -path '*/release/*' -exec rm -r {} +
      mkdir -p "$out"
      tar -c cargo | ${lib.getExe zstd} -T0 -3 -q -o "$out/cargo.tar.zst"
      runHook postInstall
    '';
    dontFixup = true;
    dontWrapQtApps = true;
    passthru = { };
  });

  tern = stdenv.mkDerivation {
    pname = "tern";
    version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;

    # The source tree without build output.
    src = lib.cleanSourceWith {
      src = lib.cleanSource root;
      filter =
        path: _type:
        let
          rel = lib.removePrefix (toString root + "/") (toString path);
        in
        !(lib.elem rel [
          "target"
          "build"
          "testenv/.demo"
          "result"
        ]);
    };

    # Rust dependencies from Cargo.lock (fetched by Nix, used offline).
    cargoDeps = rustPlatform.importCargoLock { lockFile = root + "/Cargo.lock"; };
    # The -sys crates' own copies of their C libraries (zstd...), built into libtern_ffi.a, not the system's: since
    # NixOS 26.11, the cargo hook makes them link the system's shared libraries (ZSTD_SYS_USE_PKG_CONFIG...), which
    # the C++ link of the Qt front end doesn't get from Corrosion ("undefined reference to ZSTD_compressBound").
    dontCargoUseSystemLibs = true;
    # The cargo hook's copy of the crates is dated now, newer than what was compiled from it (cargoArtifacts): cargo
    # would run every build script again. Dated like the rest of the Nix store.
    prePatch = ''
      find "$cargoDepsCopy" -exec touch -h -d @1 {} +
    '';

    nativeBuildInputs = [
      cmake
      ninja
      pkg-config
      cargo
      rustc
      rustPlatform.cargoSetupHook
      corrosion
      qt6.wrapQtAppsHook
    ];

    buildInputs = [
      qt6.qtbase
      qt6.qtwebengine
      qt6.qtsvg
      libcanberra
    ];

    cmakeFlags = [ (lib.cmakeFeature "CMAKE_BUILD_TYPE" "Release") ];

    # Start from the compiled third-party crates, in CMake's build directory.
    preConfigure = ''
      mkdir -p build
      ${lib.getExe zstd} -dc ${cargoArtifacts}/cargo.tar.zst | tar -x -C build
    '';
    passthru = { inherit cargoArtifacts; };

    # OpenPGP goes through the gpg binary (ARCHITECTURE.md §11).
    qtWrapperArgs = [ "--prefix PATH : ${lib.makeBinPath [ gnupg ]}" ];

    meta = {
      description = "Mail client for IMAP and SMTP with offline support and OpenPGP";
      homepage = "https://github.com/sebastka/tern";
      license = with lib.licenses; [
        mit
        asl20
      ];
      mainProgram = "tern";
      platforms = [
        "x86_64-linux"
        "aarch64-linux"
      ];
    };
  };
in
tern
