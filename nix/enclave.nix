{ pkgs, rustPlatform }:
let
  inherit (pkgs) lib;
  arch = pkgs.stdenv.hostPlatform.uname.processor;
  bootstrapSource = pkgs.fetchFromGitHub {
    owner = "aws";
    repo = "aws-nitro-enclaves-sdk-bootstrap";
    rev = "f718dea60a9d9bb8b8682fd852ad793912f3c5db";
    hash = "sha256-DmNnH6lqweRz1u8nza6FvgJFvDGPactpHruyq0SYkp8=";
  };
  nitroCli = import ./nitro-cli.nix { inherit pkgs rustPlatform; };
  bootstrap = pkgs.pkgsStatic.stdenv.mkDerivation {
    pname = "nitro-bootstrap-init";
    version = "f718dea";
    src = bootstrapSource + "/init";
    buildPhase = "$CC -Wall -Wextra -Werror -O2 -o init init.c";
    installPhase = ''install -Dm755 init "$out/bin/init"'';
  };
  # Oldest 6.18 release with the fixes for CVE-2026-143532 (TCP port hijack through
  # the bind shortcut, fixed in 6.18.67) and CVE-2026-145930 ("DirtyWrap", kTLS
  # page-cache write, fixed in 6.18.68). When the nixpkgs input has an older 6.18
  # kernel, the enclave is built from this release instead. A newer nixpkgs kernel
  # is used as is.
  kernelFloor = {
    version = "6.18.68";
    hash = "sha256-nX9wSFLeZNMks1g948Y5diiV37SgDveIpxCaxlkeNAs=";
  };
  kernelNixpkgs = pkgs.linuxKernel.kernels.linux_6_18;
  kernelBase =
    if lib.versionAtLeast kernelNixpkgs.version kernelFloor.version then
      kernelNixpkgs
    else
      kernelNixpkgs.override {
        argsOverride = {
          inherit (kernelFloor) version;
          modDirVersion = lib.versions.pad 3 kernelFloor.version;
          src = pkgs.fetchurl {
            url = "mirror://kernel/linux/kernel/v6.x/linux-${kernelFloor.version}.tar.xz";
            inherit (kernelFloor) hash;
          };
        };
      };
  kernelConfig =
    (kernelBase.override {
      # alldefconfig accepts a full baseline through KCONFIG_ALLCONFIG and fills
      # newly introduced options with their defaults before applying overrides.
      defconfig = "alldefconfig";
      extraMakeFlags = [ "KCONFIG_ALLCONFIG=${bootstrapSource}/kernel/microvm-kernel-config-${arch}" ];
      enableCommonConfig = false;
      autoModules = false;
      preferBuiltin = true;
      ignoreConfigErrors = false;
      structuredExtraConfig = with lib.kernel; {
        NSM = yes;
        TUN = yes;
        MODULES = no;
        # Rust may be hidden when the Rust toolchain is unavailable.
        RUST = option no;
        VIRTIO_MMIO = yes;
        VIRTIO_MMIO_CMDLINE_DEVICES = yes;
        VSOCKETS = yes;
        VIRTIO_VSOCKETS = yes;
        LOCALVERSION_AUTO = no;
        LOCALVERSION = freeform "";
        SYSTEM_TRUSTED_KEYS = freeform "";
        SYSTEM_REVOCATION_LIST = no;
        DEBUG_INFO_NONE = yes;
        # kms-server reads CPU pressure from /proc/pressure and the scheduler run and
        # wait time from /proc/schedstat. AWS's microVM config has both off.
        PSI = yes;
        SCHEDSTATS = yes;
        # /proc/config.gz shows the options of the running kernel, so the boot log
        # of the enclave can show them.
        IKCONFIG = yes;
        IKCONFIG_PROC = yes;
      };
    }).configfile;
  kernel =
    (pkgs.linuxKernel.manualConfig {
      pname = "kms-enclave-linux";
      inherit (kernelBase) version src;
      configfile = kernelConfig;
      kernelPatches = [
        {
          # Parent and enclave both run the virtio vsock driver. Its pushback
          # logic can make each side stop receiving while the other cannot
          # send, which deadlocks the vsock link. This is version 3 of AWS's
          # fix, with its context lines refreshed for Linux 6.18:
          # https://lore.kernel.org/all/20250402150646.42855-1-graf@amazon.com/
          # The problem was first described in
          # https://lore.kernel.org/all/20241115103016.86461-1-graf@amazon.com/
          name = "vsock-virtio-remove-queued-replies-pushback";
          patch = ./linux-vsock-remove-queued-replies-pushback.patch;
        }
      ];
      extraMakeFlags = [
        "KBUILD_BUILD_USER=nixbuild"
        "KBUILD_BUILD_HOST=nixbuilder"
      ];
      # These build capabilities must agree with the resolved config, without IFD.
      config = {
        CONFIG_MODULES = "n";
        CONFIG_RUST = "n";
      };
      buildDTBs = false;
    }).overrideAttrs
      (
        previous:
        lib.optionalAttrs (arch == "aarch64") {
          postInstall = (previous.postInstall or "") + ''
            # Nitro's ARM loader needs an explicit text offset, as in AWS's bootstrap build.
            chmod u+w "$out/Image"
            printf '\x00\x00\x20\x00\x00\x00\x00\x00' | dd of="$out/Image" bs=1 count=8 seek=8 conv=notrunc
          '';
        }
      );
  # On x86_64 the CPU mitigations for the user-to-kernel and user-to-user attack vectors are switched off. The
  # mitigations of the other attack vectors stay on.
  #
  # Why: the hypervisor of a Nitro enclave does not present the enclave with the actual CPU features of the hardware
  # mitigations (no Automatic IBRS, no sign of the SRSO microcode fix). The kernel then uses the much slower software
  # mitigations. Only the enclave application and its helper tools run in the enclave, so no untrusted code is on the
  # user side of these two vectors.
  #
  # TODO: report the missing CPU features problem to Amazon. Switch the mitigations on when fixed.
  kernelCmdline =
    if arch == "x86_64" then
      pkgs.runCommand "enclave-cmdline" { } ''
        printf '%s %s' "$(cat ${bootstrapSource}/kernel/cmdline/${arch}.cmdline)" \
          "mitigations=auto,no_user_kernel,no_user_user" > $out
      ''
    else
      bootstrapSource + "/kernel/cmdline/${arch}.cmdline";
in
{
  inherit
    nitroCli
    bootstrap
    kernel
    kernelCmdline
    ;
}
