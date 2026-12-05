# File: flake.nix
# Project: pgcram
# Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
# Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
# SPDX-License-Identifier: BUSL-1.1
#
# Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
# Non-production evaluation and benchmarking are permitted.
# Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
{
  description = "pgcram — виртуальное блочное устройство (ublk / io_uring) для PostgreSQL";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            rustc
            cargo
            rust-analyzer
            clippy
            rustfmt
            pkg-config
            stdenv.cc
            clang
            llvmPackages.libclang
          ];

          buildInputs = with pkgs; [
            zstd
            liburing
          ];

          # Указываем zstd-sys использовать системный zstd из Nix store
          ZSTD_SYS_USE_PKG_CONFIG = "1";
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";

          shellHook = ''
            echo "Окружение pgcram (Rust + zstd + io_uring) активировано."
          '';
        };
      }
    );
}
