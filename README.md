# TFWR Simulator

Runs *The Farmer Was Replaced* scripts without the game, with exactly the game's results, 15× to 370× faster.

![Wall time for one run of each leaderboard route: simulator vs the game's own engine](docs/benchmark.png)

One run of each leaderboard route on a Ryzen 7 9800X3D (plus six stress benchmarks), with deferred growth timers and optimistic container sharing enabled (matching the CLI/GUI). Every leaderboard run matched the game's own engine exactly. 18 of 19 routes finish in under 1 second (`Maze` 762 ms, `Dynamite` 1.46 s, `Dinosaur` 92 ms); `Underground Reset` includes a one-time sharing retry on a single seed (~365 ms per seed after the first in a batch).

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
