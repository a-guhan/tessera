{
  description = "Tessera: a shared pixel wall whose reads come from memory, kept live by Streamgres";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    process-compose-flake.url = "github:Platonic-Systems/process-compose-flake";
    services-flake.url = "github:juspay/services-flake";
  };

  outputs = inputs: inputs.flake-parts.lib.mkFlake { inherit inputs; } {
    systems = [ "aarch64-darwin" "x86_64-darwin" "x86_64-linux" "aarch64-linux" ];
    imports = [ inputs.process-compose-flake.flakeModule ];

    perSystem = { self', pkgs, lib, ... }:
      let
        port = 54330;
        databaseUrl = "postgresql://postgres@127.0.0.1:${toString port}/tessera";

        # The Rust sources only, so editing the README or the flake does not rebuild the app.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./assets ./src ./tests ];
        };

        # The app and the swarm; `withTests` also runs every test against a throwaway Postgres.
        tessera = withTests: pkgs.rustPlatform.buildRustPackage {
          pname = "tessera";
          version = "0.1.0";
          inherit src;
          cargoLock.lockFile = ./Cargo.lock;
          meta.mainProgram = "tessera";
          doCheck = withTests;
          nativeCheckInputs = [ pkgs.postgresql_17 ];
          preCheck = ''
            export PGDATA="$TMPDIR/pg"
            initdb --username=postgres --auth=trust --no-sync "$PGDATA" > /dev/null
            pg_ctl --wait --silent --log="$TMPDIR/pg.log" start -o "-c wal_level=logical -c max_replication_slots=32 \
              -c max_wal_senders=32 -c listen_addresses=127.0.0.1 -c port=54399 -c unix_socket_directories=$TMPDIR"
            trap 'pg_ctl --mode=immediate --silent stop' EXIT
            export TESSERA_TEST_DSN="postgresql://postgres@127.0.0.1:54399/postgres"
          '';
        };

        # Postgres 17 with logical replication on, and the `tessera` database with the `streamgres` publication.
        postgres = {
          imports = [ inputs.services-flake.processComposeModules.default ];
          services.postgres.pg = {
            enable = true;
            package = pkgs.postgresql_17;
            dataDir = ".tessera-pg";
            superuser = "postgres";
            inherit port;
            settings = { wal_level = "logical"; max_replication_slots = 16; max_wal_senders = 16; };
            initialDatabases = [{
              name = "tessera";
              schemas = [ (pkgs.writeText "publication.sql" "CREATE PUBLICATION streamgres FOR TABLES IN SCHEMA public;") ];
            }];
          };
          # Stop the app before Postgres, so Streamgres drops its replication slot on the way out.
          cli.options = { no-server = true; ordered-shutdown = true; };
        };
      in
      {
        packages.tessera = tessera false;

        # `nix run`: Postgres, then the wall on http://127.0.0.1:8040 once Postgres is healthy.
        process-compose.wall = {
          imports = [ postgres ];
          settings.processes.tessera = {
            command = lib.getExe self'.packages.tessera;
            environment.DATABASE_URL = databaseUrl;
            depends_on.pg.condition = "process_healthy";
            shutdown.signal = 2;
          };
        };
        packages.default = self'.packages.wall;

        # `nix run .#postgres`: Postgres alone, for running the app with `cargo run`.
        process-compose.postgres = postgres;

        # `nix run .#swarm -- --painters 300`: bots that paint and watch a running wall.
        apps.swarm = { type = "app"; program = "${self'.packages.tessera}/bin/swarm"; };

        # `nix flake check`: the build plus every test, the live Postgres ones included.
        checks.tests = tessera true;

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer postgresql_17 ];
          DATABASE_URL = databaseUrl;
        };
      };
  };
}
