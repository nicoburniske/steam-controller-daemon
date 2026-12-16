{
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "scd";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.lock
      ../Cargo.toml
      ../core
      ../ctl
      ../daemon
      ../osk
    ];
  };

  cargoLock = {
    lockFile = ../Cargo.lock;
    outputHashes."blit-ui-0.1.0" = "sha256-+c1UEhIccX+anW+pj0C1YRIHjeGgF5wyigebuf9tPVQ=";
  };
  RUSTC_BOOTSTRAP = "1";
  meta = {
    description = "Steam Controller userspace daemon";
    mainProgram = "scd";
    platforms = lib.platforms.linux;
  };
}
