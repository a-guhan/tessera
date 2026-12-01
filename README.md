<p align="center">
  <img src="assets/mark.svg" alt="Tessera" width="120">
</p>

A shared pixel wall anyone can paint. Powered by [Streamgres](https://github.com/juspay/streamgres/tree/streamlib) ([crate](https://crates.io/crates/streamgres)): every read comes from memory, kept live from Postgres's change feed.

![Tessera demo: bots paint the wall while the X-ray shows reads served from memory](assets/demo.gif)

```sh
nix run                                          # Postgres and the wall on http://127.0.0.1:8040
nix run .#swarm -- --painters 300 --viewers 100  # bots that paint and watch
nix flake check                                  # every test, against a throwaway Postgres
```
