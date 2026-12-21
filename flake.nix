{
  description = "the-iris：iris-core、irish 与 khala 的 Rust 工作区";

  inputs = {
    # 与 ~/Coding/nix-env 的主工具链同一频道，避免两套 glibc 混用。
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

    # 26.11 快照只用来取两样 26.05 缺少或不新的东西：
    # 一是 kache（~/.cargo/config.toml 把 rustc-wrapper 设成它，缺了就每次 cargo 都失败）；
    # 二是 rustc 1.99（26.05 只带 1.95，比系统 rustc 1.96 还旧，达不到 rig 0.47.2 与
    # 工作区 rust-version = "1.97.1" 的底线）。
    nixpkgs-tools.url =
      "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1126808.619c39f6eac5/nixexprs.tar.zst";
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-tools,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      eachSystem =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            pkgs = nixpkgs.legacyPackages.${system};
            toolsPkgs = nixpkgs-tools.legacyPackages.${system};
          }
        );
    in
    {
      devShells = eachSystem (
        { pkgs, toolsPkgs }:
        {
          default = pkgs.mkShell {
            # Rust 工具链整组取自 26.11 快照，保证四个包版本一致。
            # 工作区 Cargo.toml 的 rust-version = "1.97.1"（rig 0.47.2 的下限）；
            # 26.05 的 1.95 不满足。
            packages = [
              toolsPkgs.cargo
              toolsPkgs.rustc
              toolsPkgs.rustfmt
              toolsPkgs.clippy
              toolsPkgs.rust-analyzer

              # 链接器。容器里没有 cc，cargo 会报 linker `cc` not found。
              pkgs.gcc

              # 配置渲染器与测试（irisos/render-config.py、irisos/tests）。
              pkgs.python3

              # 构建/验收镜像时查 base digest 与解析 JSON（README §3.2）。
              pkgs.skopeo
              pkgs.jq

              # rustc-wrapper，与 ~/.cargo/config.toml 一致。
              toolsPkgs.kache

              # 桌面壳（Tauri 2）的 Linux 链接与打包依赖：WebKitGTK 4.1、
              # GTK 3、libsoup 3 的 pkg-config 文件，以及 Tauri CLI。
              pkgs.pkg-config
              pkgs.gtk3
              pkgs.gtk3.dev
              pkgs.libsoup_3
              pkgs.libsoup_3.dev
              pkgs.webkitgtk_4_1
              pkgs.webkitgtk_4_1.dev
              pkgs.librsvg
              pkgs.cargo-tauri
            ];

            shellHook = ''
              # 与 kache 守护进程用同一个缓存目录，否则缓存会分成两份。
              export KACHE_CACHE_DIR="$HOME/.cache/kache"

              # 可选代理：只有显式设置 NIX_ENV_PROXY 时才导出代理变量
              # （例如 NIX_ENV_PROXY=http://127.0.0.1:7890 nix develop）；
              # 环境里已有的 http_proxy/https_proxy 保持不变。
              if [ -n "''${NIX_ENV_PROXY:-}" ]; then
                export http_proxy="$NIX_ENV_PROXY"
                export https_proxy="$NIX_ENV_PROXY"
                export all_proxy="$NIX_ENV_PROXY"
                export HTTP_PROXY="$http_proxy"
                export HTTPS_PROXY="$https_proxy"
                export ALL_PROXY="$all_proxy"
              fi
              if [ -n "''${http_proxy:-}''${https_proxy:-}''${HTTP_PROXY:-}''${HTTPS_PROXY:-}" ]; then
                export no_proxy="''${no_proxy:-localhost,127.0.0.1,::1,*.local,host.containers.internal}"
                export NO_PROXY="$no_proxy"
              fi

              echo "the-iris devShell: $(rustc --version)"
            '';
          };
        }
      );

      # nix flake check 只跑不依赖网络的离线检查：python 单测、provision.sh 语法、
      # render-config 校验与 rustfmt 排版检查。完整的仓库门禁是 scripts/verify.sh；
      # 其中 cargo test / clippy 要联网取依赖 crate 与 target 缓存，nix 沙箱里跑
      # 不了，所以这里用 VERIFY_SKIP_CARGO=1 复用同一份离线步骤。
      checks = eachSystem (
        { pkgs, toolsPkgs }:
        {
          verify = pkgs.runCommand "the-iris-verify" {
            nativeBuildInputs = [
              pkgs.python3
              toolsPkgs.rustfmt
            ];
          } ''
            cp -r ${self} repo
            chmod -R u+w repo
            cd repo
            VERIFY_SKIP_CARGO=1 bash scripts/verify.sh
            # 等价于 cargo fmt --check：按工作区 edition 逐个文件检查排版，
            # 避开 cargo fmt 在沙箱里解析依赖时要联网的问题。
            find crates -name '*.rs' -not -path '*/target/*' -print0 | xargs -0 rustfmt --edition 2024 --check
            touch $out
          '';
        }
      );

      formatter = nixpkgs.lib.genAttrs systems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
