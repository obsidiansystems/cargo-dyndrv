{
  lib,
  stdenv,
  runCommand,
  buildPackages,
  rustPlatform,
  cargo,
  writeExtern,
  writers,
  cargo-dyndrv,
}:
{
  extern ? { },
  # pkg-config module name to the `pkgconfig` directories providing it, for
  # packages with `system-deps` metadata (see `cargo-dyndrv/src/system_deps.rs`)
  pkgConfigMap ? { },
  pname ? "",
  version ? "",
  name ? "${pname}-${version}",
  outputs,
  ...
}@args:
let
  dyndrvAsCargo = runCommand "cargo-dyndrv-cargo" { } ''
    mkdir -p $out/bin
    ln -s ${lib.getExe buildPackages.cargo-dyndrv} $out/bin/cargo
  '';

  baseDerivation = rustPlatform.buildRustPackage (
    (lib.removeAttrs args [ "extern" "pkgConfigMap" ])
    // {
      name = "cargo-dyndrv-build";

      env = (args.env or { }) // {
        CARGO = lib.getExe buildPackages.cargo;
        EXTERN_PATH = writeExtern extern;
        PKG_CONFIG_MAP = writers.writeJSON "pkg-config-map.json" pkgConfigMap;
        PKG_CONFIG = lib.getExe buildPackages.pkg-config;
        HOST_CC = lib.getExe buildPackages.stdenv.cc;
        # NIX_BUILD_TOP seems like it would be convenient, but it is also set in dev shells
        CARGO_DYNDRV_IN_DRV = "";
      };
      nativeBuildInputs = (args.nativeBuildInputs or [ ]) ++ [
        dyndrvAsCargo
      ];

      # Each output is a derivation
      outputs = lib.map (name: "${name}.drv") outputs;

      doCheck = false;
      dontInstall = false;
      dontCargoInstall = true;
      dontFixup = true;

      requiredSystemFeatures = [ "builder-rpc-v0" ];

      # nixpgks stdenv assumes $out exists, but it does not with builder-rpc-v0
      out = "/nonexistant";

      __contentAddressed = true;
      outputHashMode = "text";
      outputHashAlgo = "sha256";

    }
  );

in
runCommand name
  {
    preferLocalBuild = true;
    passthru.base = baseDerivation;
    inherit outputs;

    out = "/nonexistant";

    __contentAddressed = true;
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
  }
  (
    lib.concatMapStringsSep "\n" (output: ''
      ln -sL ${
        builtins.outputOf baseDerivation.${"${output}.drv"}.outPath "out"
      } ${builtins.placeholder output}
    '') outputs
  )
