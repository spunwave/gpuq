# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 spunwave
{
  lib,
  rustPlatform,
  fetchFromGitHub,
  installShellFiles,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "gpuq";
  version = "0.6.0";

  src = fetchFromGitHub {
    owner = "spunwave";
    repo = "gpuq";
    tag = "v${finalAttrs.version}";
    # Fill in after the v0.6.0 tag exists (packaging/README.md, release checklist step 3).
    hash = lib.fakeHash;
  };

  # Fill in after the v0.6.0 tag exists.
  cargoHash = lib.fakeHash;

  nativeBuildInputs = [ installShellFiles ];

  postInstall = ''
    installManPage man/*.1
    installShellCompletion --cmd gpuq \
      --bash completions/gpuq.bash \
      --zsh completions/_gpuq \
      --fish completions/gpuq.fish

    install -Dm644 packaging/systemd/gpuq.service $out/lib/systemd/system/gpuq.service
    install -Dm644 packaging/systemd/gpuq.user.service $out/lib/systemd/user/gpuq.service
    substituteInPlace $out/lib/systemd/system/gpuq.service $out/lib/systemd/user/gpuq.service \
      --replace-fail /usr/bin/gpuq $out/bin/gpuq
    mkdir -p $out/share/doc/gpuq
    cp -r --no-preserve=mode examples $out/share/doc/gpuq/
  '';

  meta = {
    description = "GPU scheduler for Linux";
    homepage = "https://github.com/spunwave/gpuq";
    changelog = "https://github.com/spunwave/gpuq/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = lib.licenses.gpl3Plus;
    maintainers = with lib.maintainers; [ ];
    mainProgram = "gpuq";
    platforms = lib.platforms.linux;
  };
})
