{
  lib,
  rustPlatform,
  pkg-config,
}:
rustPlatform.buildRustPackage {
  pname = "mpvsync";
  version = (lib.importTOML ./mpvsync/Cargo.toml).package.version;

  src = ./mpvsync;
  cargoLock.lockFile = ./mpvsync/Cargo.lock;

  nativeBuildInputs = [ pkg-config ];

  postInstall = ''
    mkdir -p $out/share/mpv/scripts
    ln -s $out/lib/libmpvsync.so $out/share/mpv/scripts/mpvsync.so
  '';

  passthru.scriptName = "mpvsync.so";

  meta = {
    description = "mpv C plugin for synchronized watch-along rooms";
    homepage = "https://github.com/make-42/mpvsync";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
  };
}
