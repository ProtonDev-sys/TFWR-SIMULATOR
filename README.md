# TFWR Simulator

Runs *The Farmer Was Replaced* scripts without the game, with exactly the game's results, 17× to 735× faster.

![Wall time for one run of each leaderboard route: simulator vs the game's own engine](docs/benchmark.png)

One run of each leaderboard route on one core of a Ryzen 7 9800X3D, start-up included. Every run matched the game's own engine exactly. The stress benchmarks are in [bench/stress](bench/stress).

## Install

Download `tfwr-sim` for Windows from [Releases](https://github.com/ProtonDev-sys/TFWR-SIMULATOR/releases/latest). Release builds are profile-guided, the fastest kind.

On Linux, or to build it yourself, use [Rust](https://rustup.rs/) 1.99 or newer:

```sh
cargo install --git https://github.com/ProtonDev-sys/TFWR-SIMULATOR --locked
```

## Use

Double-click `tfwr-sim` to open it in your browser. Paste a script, or drop your `.py` files or save folder into the page. Pick a leaderboard and the number of seeds, and press Run to see the mean, median, best and worst times. Closing the console window stops it.

From a terminal:

```sh
tfwr-sim path/to/Saves/Save0/hay_single.py --leaderboard hay_single --count 500
tfwr-sim --help
```

This runs the script on seeds 1 to 500 and summarises the times. It can import the other scripts in its folder.

The first run reads the game data from your own Steam copy. If it isn't found, add `--game-root "path/to/The Farmer Was Replaced"`.

Unofficial. [MIT license](LICENSE).
