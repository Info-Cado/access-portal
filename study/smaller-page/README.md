# Study: smaller Page Down (status: stopped early, nothing measured)

The session was told to stop before any prototype or test program was written.
This folder holds no code. Nothing below was measured. It is arithmetic on
numbers measured on a real Windows PC (branch at e4506dd):

| link | Page Down bytes | time until sharp |
|---|---|---|
| 5 Mbit/s, 80 ms | ~32 KB | 241 ms |
| 1 Mbit/s, 200 ms | ~32 KB | 571 ms |

## What the bytes are worth

- 32 KB at 1 Mbit/s is ~256 ms of transfer: 45% of the 571 ms.
- 32 KB at 5 Mbit/s is ~51 ms of transfer: 21% of the 241 ms.
- The rest (~315 ms and ~190 ms) is delay, encode, decode and draw, which smaller
  data does not shorten.

A 25% total gain needs:

- at 1 Mbit/s: 143 ms less, so at least 56% fewer bytes with no added encode or
  decode time;
- at 5 Mbit/s: 60 ms less, more than the whole transfer (51 ms). No method that
  only shrinks bytes can reach 25% there.

## Methods (not built, not measured)

| method | likely byte cut (guess, not measured) | 1 Mbit/s total saved | 5 Mbit/s total saved | browser |
|---|---|---|---|---|
| 1. one deflate stream per batch (DecompressionStream, per-tile PNG fallback) | 25-45% | ~65-115 ms (11-20%) | ~13-23 ms (5-10%) | Chrome/Edge 80+, Firefox 113+, Safari 16.4+; fallback needed for older iOS |
| 2. better preparation (prediction, index planes) | 10-25% on top | small | negligible | all (JS) |
| 3. letter store / dictionary across frames | maybe 50-70% on text pages | ~130-180 ms if decode is cheap | ~25-35 ms | WASM or JS; new cache state |
| 4. region size / level by link speed | few % | small | negligible | all |

Only 3 could plausibly cross 25% at 1 Mbit/s, and only if the guessed cut holds;
it is also the largest change (new shared state that the cache, copies and the
repair after a lost picture must all keep consistent). Method 1 is the cheapest
to build but by this arithmetic stays under 25%.

## How to continue

Build method 1 first as the measuring stick (whole-batch deflate of the existing
palette indices, decoded with DecompressionStream), on screens rendered from free
fonts, and time encode, decode and draw in headless Chromium. Only if Page Down
bytes fall below ~14 KB with no added CPU does it meet the 25% bar at 1 Mbit/s.
