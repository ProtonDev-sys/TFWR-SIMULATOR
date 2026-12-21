# TFWR Simulator

Runs *The Farmer Was Replaced* scripts without the game, with exactly the game's results, 15× to 360× faster.

![Wall time for one run of each leaderboard route: simulator vs the game's own engine](docs/benchmark.png)

One run of each leaderboard route on a Ryzen 7 9800X3D (plus six stress benchmarks). Every leaderboard run matched the game's own engine exactly. On real CLI runs with deferred growth timers and container sharing enabled, 18 of 19 routes finish in under 0.75 s (e.g. Maze in ~0.73 s, Dynamite in ~1.42 s).

## Install

Download `tfwr-sim` for Windows or Linux from [Releases](https://github.com/ProtonDev-sys/TFWR-SIMULATOR/releases/latest). Release builds are profile-guided, the fastest kind.

Or build it yourself with [Rust](https://rustup.rs/) 1.99 or newer:

```sh
cargo install --git https://github.com/ProtonDev-sys/TFWR-SIMULATOR --locked
```

## Use

Double-click `tfwr-sim` to open it in your browser. Paste a script, pick a leaderboard and the number of seeds, and press Run to see the mean, median, best and worst times. Closing the console window stops it.

From a terminal:

```sh
tfwr-sim path/to/Saves/Save0/hay_single.py --leaderboard hay_single --count 500
tfwr-sim --help
```

This runs the script on seeds 1 to 500 and summarises the times. Scripts that import other files run from the terminal, which reads the whole folder.

The first run reads the game data from your own Steam copy. If it isn't found, add `--game-root "path/to/The Farmer Was Replaced"`.

Unofficial. [MIT license](LICENSE).
