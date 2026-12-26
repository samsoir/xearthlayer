# Changelog

All notable changes to XEarthLayer will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

#### Network

- **Imagery over HTTP/2** ([#504](https://github.com/samsoir/xearthlayer/issues/504)): XEarthLayer now downloads imagery over HTTP/2 from every provider whose servers offer it (Bing, Google, GO2, Mapbox and USGS today), carrying up to 100 requests on each connection. A `network.connections` level still sets how many requests are in flight, so it still sets how much of a shared connection XEarthLayer uses, but those requests now travel on a handful of connections per server where they took one each: at `high`, a server used at most 16 sockets where HTTP/1.1 used about 1,800 to 2,100 in measurements against the real providers. Home routers that drop the network when their connection table fills ([#353](https://github.com/samsoir/xearthlayer/issues/353)) see a small fraction of the connections. Which protocol a server speaks is found from its first answer each session, so a provider that turns HTTP/2 on is used that way without an update; ArcGIS answers HTTP/1.1 today and keeps the limits 0.5.2 already set, and Apple moves to servers that speak HTTP/2 (below). GO2 now downloads over `https`, which is how its servers offer HTTP/2; its tiles are the same bytes as over `http`, so GO2 caches stay valid. Package downloads also share one client, so parts from one server travel on one HTTP/2 connection. The dashboard's Provider line shows `(http/2)` after the provider's name, `bing (http/2)`, while its servers answer over HTTP/2.
- **Apple imagery over HTTP/2** ([#506](https://github.com/samsoir/xearthlayer/issues/506)): Apple imagery now downloads from Apple's own satellite servers (`gspe11-ssl.ls.apple.com`), which speak HTTP/2, instead of the MapKit JS servers, which speak only HTTP/1.1. The tiles are the same bytes, so Apple caches stay valid. If Apple's own servers refuse XEarthLayer's access key while the MapKit JS servers still accept it, XEarthLayer uses the MapKit JS servers and tries Apple's own again after 1, 2, 4 and so on up to 64 minutes. The same happens if Apple's own servers cannot be reached at all, for instance when a DNS blocklist covers them: after three failed connections in a row while the MapKit JS servers answer, XEarthLayer uses the MapKit JS servers. The dashboard's Provider line shows `apple (http/2)` only while Apple is on HTTP/2. The access key is now renewed before it expires, every 24 minutes, so Apple downloads no longer fail together every half hour. Imagery downloads also accept gzip-compressed answers, which Apple's servers send.

#### Textures

- **Tiles go to whichever of the CPU and the GPUs will finish them first** ([#475](https://github.com/samsoir/xearthlayer/issues/475), [#487](https://github.com/samsoir/xearthlayer/issues/487)): The new `texture.compressor = auto` sends each tile X-Plane is waiting for to the CPU or to one of XEarthLayer's GPUs, whichever is expected to finish it first. XEarthLayer measures each GPU at startup, a second or two during which the CPU encodes, and goes on measuring the GPUs and the CPU as tiles finish, so the figures follow X-Plane's load, the temperature and the driver in use. A GPU takes a tile whenever it would be ready about as soon as one CPU core, which leaves X-Plane its cores; prefetch tiles go to a GPU whenever one is ready, and to the CPU only when none is. A GPU's figure counts the time a tile takes to reach it as well as its own time. A GPU whose figures have had no new measurement for 30 seconds is given one tile X-Plane is waiting for, to measure it again, so a figure taken in a slow moment does not keep the GPU idle for the rest of the flight. Each tile X-Plane is waiting for is checked once more just before it is handed to its GPU, counting only the tiles decided before it, so a burst sent to a GPU no longer sends its own first tiles back to the CPU. A GPU that fails leaves the schedule and its tiles go to the other GPUs or the CPU, with the same bytes `ispc` makes. `ispc` stays the default, and on macOS `auto` encodes on the CPU.
- **Several GPUs, and X-Plane's left alone** ([#487](https://github.com/samsoir/xearthlayer/issues/487)): A new `[gpu]` section says which GPU X-Plane renders with (`gpu.xplane_device`) and which GPUs XEarthLayer encodes on (`gpu.devices`): `auto`, the default, is every GPU except X-Plane's, or a comma-separated list such as `integrated, RTX 4090`. Left empty, X-Plane's GPU is taken to be the discrete GPU when there is exactly one, else the integrated GPU; with several discrete GPUs XEarthLayer cannot tell, and `auto` leaves them all alone until `gpu.xplane_device` is set, which `xearthlayer config gpu` does. Each GPU gets its own worker, and with `auto` the tiles are spread across them. XEarthLayer checks these settings when it starts, with its other startup checks and before anything is mounted: a `gpu` setting that matches no GPU stops it with the list of the GPUs it found, and anything doubtful is printed before the dashboard opens and counted on its Status pane. One line in the log names X-Plane's GPU and XEarthLayer's. On a machine with two GPUs or more, `xearthlayer setup` asks which GPU renders X-Plane, saves it, and offers the others. macOS has no `[gpu]` section: X-Plane renders with the Mac's one GPU, and `xearthlayer config get` and `config set` refuse its keys there.
- **Two GPUs of one model, told apart** ([#487](https://github.com/samsoir/xearthlayer/issues/487)): `gpu.xplane_device` and `gpu.devices` now take a GPU's PCI address, `pci:0000:01:00.0`, or `pci:01:00.0` as `lspci` prints it; `xearthlayer diagnostics` lists each GPU's. The setup wizard writes it for a GPU whose name another GPU shares, so two identical cards can be one for X-Plane and one for XEarthLayer; the startup line in the log and the dashboard tell them apart by their address. A `gpu.xplane_device` that could mean several GPUs, such as `discrete` on a PC with two, now means all of them, and XEarthLayer leaves each alone rather than guessing which one X-Plane uses; a `gpu.devices` entry that matches several GPUs takes the first that is not X-Plane's. A card two Vulkan drivers both report (amdvlk and RADV) is listed once.
- **`xearthlayer config gpu`** ([#487](https://github.com/samsoir/xearthlayer/issues/487)): lists the GPUs with their kind and PCI address, asks which one X-Plane renders with (starting on the one the configuration names) and which of the others XEarthLayer may use, as the setup wizard does, and saves the answers; "Not sure" changes nothing. Without a terminal it prints the GPUs and the current settings. It is refused while XEarthLayer runs, and on macOS there is nothing to choose.
- **A Processors pane on the dashboard** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): one line for the CPU and one for each GPU XEarthLayer started, each with its load split between the tiles X-Plane is waiting for and prefetch, a sparkline of the last twelve seconds, the tiles it encodes per second, and the tiles waiting for it. A GPU that failed keeps its line, in red, with the reason. The Status pane's line reads `Encoding  auto: CPU + 2 GPUs`, or `ispc`, or `gpu: Radeon 890M`, and says how many GPUs failed.
- **`run --compressor`** ([#487](https://github.com/samsoir/xearthlayer/issues/487)): `xearthlayer run --compressor auto` (or `ispc`, `gpu`, `software`) picks the encoder for one session, to compare them without editing the configuration.
- **Each GPU's faster compression kernel** ([#484](https://github.com/samsoir/xearthlayer/issues/484), [#477](https://github.com/samsoir/xearthlayer/issues/477)): before its first tile, each GPU compresses a synthetic tile with both of XEarthLayer's GPU kernels and keeps the faster, which depends on the GPU and its driver. The figures are in the log, and `xearthlayer diagnostics` measures them again on request (with `gpu` or `auto`), with one CPU core's figure beside them.

#### Prefetch

- **Prefetch steps back when X-Plane drops below 30 fps** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): prefetching tiles ahead of the aircraft costs the simulator frames, whichever unit encodes them: every tile is downloaded and decoded on the CPU, and on an integrated GPU its copy competes with X-Plane for memory. With prefetch fully open it has cost up to 10 fps. Now, when X-Plane runs below 30 fps for two seconds, XEarthLayer limits the rate prefetch tiles start to half the highest rate prefetch has kept up over ten seconds this session, then, every two seconds the frame rate stays low, to half the rate prefetch actually ran at, never below a tenth of that highest rate. It raises the limit by a tenth of that highest rate for every ten seconds X-Plane spends at 30 fps or more, so a short dip delays the next raise by its own length rather than starting the ten seconds again, until prefetch is open again. A simulator that never reaches 30 fps (VR, heavy scenery) is not held at a tenth for the whole flight: after 30 seconds at that floor still below 30 fps, XEarthLayer takes the frame rate there as X-Plane's own and judges against nine tenths of it, lowering that figure by a quarter at most each time, until X-Plane holds 30 fps for ten seconds. The tiles X-Plane is waiting for are never limited; the prewarm of `run --airport` is limited as prefetch is. It reads the frame rate from the X-Plane Web API and does nothing while X-Plane is paused, in replay or loading scenery. The dashboard's Processors pane shows a Frame Rate Governor column, lined up with the third column of the panes around it: a traffic light and what it is doing (`waiting for X-Plane`, `active, open`, `active, limiting 25%`), and the Prefetch line reads `Throttled (frame rate)` while it limits. There is no setting.

### Changed

#### Network

- **Lower connection levels, and a new `medium` level** ([#353](https://github.com/samsoir/xearthlayer/issues/353)): `network.connections` has four levels now. `high` (still the default) opens 75% of `max`, the new `medium` 50% and `low` 25%, where 0.5.1 opened 80% at `high` and 65% at `low`. For the imagery X-Plane is waiting on that is 768, 512 and 256 requests in flight, and as many again for prefetch. @Fshrink's internet provider box dropped the whole network at `high` within a minute of a scene load, while `low` in 0.5.1 still opened 666 connections; with a test build limited to 256 the same scene loaded in about six minutes with no failed downloads and the network stayed up, so `low` now opens 256. **After upgrading, `high` opens a quarter fewer connections than `max` rather than a fifth fewer, and `low` opens far fewer than before**; to keep the old limits, choose `max`. `xearthlayer setup` now says, before it asks, that a network dropping out while XEarthLayer downloads is what this setting fixes, and how to change it later. See [Configuration](docs/configuration.md#if-your-network-drops-out). Thanks to @Fshrink for the test runs.

#### Textures

- **`texture.gpu_device` is now `gpu.devices`** ([#487](https://github.com/samsoir/xearthlayer/issues/487)): The GPU setting moved from `[texture]` to the new `[gpu]` section, as `gpu.devices`, and now takes a list. A configuration written by 0.5.1 loads unchanged and selects the same GPU: XEarthLayer reads `texture.gpu_device` as `gpu.devices` until `xearthlayer config upgrade` moves it, and prints the move. 0.5.1's default, `integrated`, becomes `gpu.devices = auto`, which selects the same GPU on every PC with an integrated GPU (on a PC whose only GPU is discrete, `gpu` with `integrated` refused to start in 0.5.1 and now encodes on the discrete GPU, with the warning), and `config upgrade` suggests `xearthlayer config gpu` to say which GPU X-Plane renders with. On macOS the old setting is dropped. With the new default, `gpu.devices = auto`, XEarthLayer encodes on every GPU except X-Plane's; it encodes on X-Plane's GPU, with a warning, only when the list names it or, with `texture.compressor = gpu`, when the list selects no other GPU (a 0.5.1 `discrete` on a PC whose one discrete GPU renders X-Plane). Three differences from 0.5.1: a file with no `gpu_device` line meant `integrated` in 0.5.1 and now means `auto`, so `gpu` on a PC whose one GPU is discrete now encodes on it, with the warning, where 0.5.1 refused to start; a name now selects the GPU named exactly before one whose name contains it, so `NVIDIA GeForce RTX 4070` on a machine with an RTX 4070 Ti and an RTX 4070 selects the RTX 4070, where 0.5.1 could select the Ti; and the warning for a GPU shared with X-Plane now reads `GPU encoding is on <GPU> (<kind>), the GPU X-Plane renders with`, or `which may be the GPU X-Plane renders with` when XEarthLayer can only guess, and ends with what to do in the mode in use: with `auto`, take the GPU out of `gpu.devices`; with `gpu`, set `texture.compressor = ispc` or keep `gpu` for prewarming while X-Plane is closed. When XEarthLayer can only guess, one line, not every line, says to run `xearthlayer config gpu`. A 0.5.1 `gpu_device` holding a comma (llvmpipe's name, for one) cannot be one entry of the new list: it is dropped, `gpu.devices` stays `auto`, and `config upgrade` says so. The upgrade's backup keeps the old line: 0.5.1 run on an upgraded file goes back to its default, `integrated`.
- **The software encoder chooses colours as GPUs show them** ([#448](https://github.com/samsoir/xearthlayer/issues/448)): With `texture.compressor = software`, each texel's colour is now chosen against the colours a GPU actually decodes from the compressed block, rather than an approximation of them. The software encoder's textures change slightly and are a little closer to the imagery. The default encoder (ISPC) and the GPU encoder are not affected.
- **A second GPU compression kernel** ([#484](https://github.com/samsoir/xearthlayer/issues/484)): With `texture.compressor = gpu`, XEarthLayer now carries its own GPU code for the step that compresses a tile, next to the general-purpose library it used until now. Which of the two is faster depends on the GPU and its driver: on one small integrated GPU XEarthLayer's own code took half the time of the library's with one Mesa version and twice the time with a newer one. Both make textures as close to the original imagery as the CPU encoder's. Each GPU now measures both at startup and keeps the faster (above). Thanks to @mmaechtel, who wrote the kernel and measured it.
- **The CPU copies each tile to the GPU** ([#486](https://github.com/samsoir/xearthlayer/issues/486)): The 64 MB copy of a tile into the GPU's upload memory now happens on the thread that built the tile, not on the GPU's one worker thread, so the worker only hands work to the GPU and the GPU is kept busier. The worker keeps two tiles' memory ready for the session, as it already did once two tiles were in flight. A tile X-Plane is waiting for may use both. Prefetch uses one, to copy its next tile while the GPU works on the one before, so the copy and the GPU no longer take turns; a tile X-Plane is waiting for that finds no memory free takes that one, and the prefetch tile copies again later.
- **A busy GPU no longer holds up the tiles X-Plane is waiting for, with `auto`** ([#502](https://github.com/samsoir/xearthlayer/pull/502), [#464](https://github.com/samsoir/xearthlayer/issues/464)): With `texture.compressor = gpu` in 0.5.1, the tiles X-Plane was waiting for queued behind the GPU, up to 32 of them, even while the CPU had time to spare, so on a small integrated GPU a scene load was slower with `gpu` than with the default `ispc`. @mmaechtel's change compressed such tiles on the CPU while the GPU was busy, and measured it: at EDDK on a 2-CU integrated GPU, X-Plane waited 161 ms for a tile at the median, against 319 ms before and 162 ms with `ispc`. In this release that overflow to the CPU lives in `auto`, which decides for each tile from what it has measured. **`gpu` now sends every tile to a GPU and waits for it, as in 0.5.1**, the CPU taking a tile only after a GPU failure or, for a tile X-Plane is waiting for, a wait past two seconds: it is there to compare. Thanks to @mmaechtel, who wrote and measured it.
- **Tiles are built a chunk row at a time** ([#449](https://github.com/samsoir/xearthlayer/issues/449)): With the CPU encoders (`ispc`, the default, and `software`), a tile is no longer put together as one 4096 by 4096 image before it is compressed. Each of its 16 rows of chunks is decoded, compressed and shrunk for the smaller mipmap levels on its own, so a tile being built holds about 16 MiB of memory instead of about 75 in a measurement (both figures are the tile's image data and finished file; the downloaded chunks come on top of each), and the bytes of each tile are exactly what they were. A scene load with many tiles in flight should need far less memory. A tile encoded on a GPU still goes to it as one whole image.
- **Prefetch tiles bound for a GPU wait without their image** ([#532](https://github.com/samsoir/xearthlayer/issues/532)): with `gpu` and `auto`, each prefetch tile sent to a GPU was put together as a 64 MB image before it waited for the GPU, so every prefetch core could hold one: on a KPDX scene load with `auto`, 14 such images, about 850 MB more memory while prefetch ran. Now at most four prefetch tiles per GPU are put together ahead of it; the others wait with only their downloaded imagery, so a GPU holds at most five prefetch images (320 MB) including the one it is working on. If the GPU fails meanwhile, they are built on the CPU.
- **A lone tile is built on several cores** ([#450](https://github.com/samsoir/xearthlayer/issues/450)): When X-Plane waits for a single tile and the CPU has cores to spare, up to four of them help build it, so in a measurement with detailed synthetic imagery it is ready about 3.8 times faster than before. Only cores that are idle at that moment are lent, and the dashboard counts them as CPU in use; a tile that starts building just after may wait for a lent core until the lone tile is built. Prefetch never borrows cores. With `gpu` and `auto`, the cores lent to a tile bound for a GPU help decode its image and are given back before it waits for the GPU. In the same measurement, with every core building tiles at once, throughput is not lower than before (126 tiles per second against 114, the whole-image path against the chunk-row build, with synthetic imagery on 32 threads).

- **The `GPU encode sample` line** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): each line now names its GPU (`device`) and counts the tiles moved to the CPU at the hand-off (`rerouted`) and the prefetch tiles that gave their memory to a tile X-Plane was waiting for and were sent again (`yielded`). Its queue depth now counts every tile waiting for that GPU, from its first wait to its end, rather than only the tiles queued at the GPU's worker.

#### Dashboard

- **The Prefetch System pane shows the backlog burning down** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): its second line was the prefetch lane's utilization, which the new Processors pane already shows unit by unit. It now reads `Backlog:` with the tiles prefetch has still to finish, running and waiting, and a sparkline of the last two minutes, each cell five seconds, scaled to the highest backlog in that window, so each batch starts at full height and drains. It is drawn in grey so it does not compete with the Processors pane.

### Removed

- **The `generation.threads` setting** ([#442](https://github.com/samsoir/xearthlayer/issues/442)): it was documented as the number of threads generating tiles, but nothing read it. How many tiles XEarthLayer generates at once is derived from the number of CPU cores, and is deliberately not a setting. `xearthlayer config upgrade` removes `threads` from the `[generation]` section of `config.ini`, and a file that still sets it loads as before.

### Fixed

#### Network

- **One stalled download no longer turns a tile magenta** ([#491](https://github.com/samsoir/xearthlayer/issues/491)): a tile is 256 small images, and X-Plane gets the magenta placeholder if the tile is not ready within `generation.timeout` (10 seconds). Each image download could also wait 10 seconds before it was retried, so on a line that loses packets one stalled image out of 256 used the whole tile's time, and its retry started after X-Plane already had the placeholder. @mmaechtel's flight log showed 94 placeholders in an hour on a degraded line, although almost every stalled image was downloaded on its retry. Now, for the tiles X-Plane is waiting for, an image still downloading a third of the way to the tile's deadline gets a second request beside the first, and whichever answers first is used, so a stall leaves time to recover. The first request is never cut short, so a slow line keeps images that are slow but arriving. A healthy line answers long before a second request would go out, and prefetch downloads are unchanged. Second requests count against `network.connections` like any other. Thanks to @mmaechtel for the log that showed it.
- **The connection limit now holds when a router slows down** ([#353](https://github.com/samsoir/xearthlayer/issues/353)): `network.connections` limited the image requests in flight, but not the connections being opened for them. When a request found a connection free before its own new one was ready, it took the free one, and the new connection went on opening in the background, counted by nothing. While connections open quickly that costs little, but a router that is already struggling answers new connections late, so they piled up and slowed it further: in one flight, 26,000 connections were waiting for an answer at once with the limit at 256, and the whole house lost its internet until the router was restarted. Now every connection being opened counts against a limit that `network.connections` sets with the others, and one that is not open within 5 seconds is given up rather than retried by the router for minutes. Thanks to @Fshrink for the flight logs and connection counts that showed it.
- **A tile X-Plane has given up on stops downloading at once** ([#407](https://github.com/samsoir/xearthlayer/issues/407)): when a tile passes `generation.timeout` and X-Plane gets the placeholder, its job is cancelled so its downloads stop and their connections go to the tiles X-Plane is still waiting for. The cancel only took effect the next time the executor had something else to do, so on a quiet moment a timed-out tile kept downloading until it finished. It now stops at once.

#### Prewarm

- **Prewarm covers everything X-Plane loads at startup** ([#508](https://github.com/samsoir/xearthlayer/issues/508)): `run --airport` prepared a fixed grid of 3 by 4 one-degree areas centred on the airport's own area, always taking the extra column to the west. At KSFO, which sits in the eastern part of its area, X-Plane then loaded a column to the east that prewarm never prepared, and about 520 tiles were downloaded while the simulator waited, with Apple, Bing and GO2 alike. Prewarm now takes X-Plane's scenery window centred on the airport itself (about 3 degrees of latitude by 3.8 of longitude at KSFO) and adds half a degree on every side, so what X-Plane loads at startup is already cached, including what it loads a little beyond its usual window. At KSFO that is 5 by 6 areas instead of 3 by 4; ocean costs nothing. **The `prewarm.grid_rows` and `prewarm.grid_cols` settings are removed**: the area is computed, and `xearthlayer config upgrade` removes the settings from `config.ini`. A file that still sets them loads as before.

#### Textures

- **One "Encoding failed" in the log** ([#446](https://github.com/samsoir/xearthlayer/issues/446)): A tile whose encode failed was logged as "Encoding failed: Encoding failed: ..."; it now reads once.

#### Cache

- **The disk cache sizes drop as soon as GC frees space** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): after the disk cache's garbage collection deleted old tiles, the Caches pane and the `dds_disk_mb`, `chunk_disk_mb` and `chunk_index_entries` figures in the flight log kept the old size until the next tile was written to disk. When nothing was written again, as after X-Plane quit, they stayed high until XEarthLayer stopped: 339 GB shown against about 294 GB on disk on a test flight. Each GC batch now reports the new size when it finishes, and so does a read that finds a cached file gone from the disk.

#### Telemetry

- **Telemetry coming back is logged** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): when X-Plane stopped sending its position for a few seconds the log said `Telemetry timeout, marking as disconnected`, but nothing when it came back, so the log could not tell a short gap from a lost connection. The return is now logged as `Telemetry back, marking as connected`, with how long telemetry was out (`gap_ms`).

#### Packages

- **A package cancelled as its download finishes is no longer queued for install** ([#500](https://github.com/samsoir/xearthlayer/issues/500)): if a cancel landed just as a package's last part arrived, the package went to the install queue anyway and reported Cancelled only when the installer reached it, after every install ahead of it. Nothing was installed, but the cancel was late. It now ends as Cancelled at once, its downloaded parts deleted first. This also fixes a test that failed now and then in CI.

### Security

- **Keys stay out of the flight log** ([#475](https://github.com/samsoir/xearthlayer/issues/475)): when a tile download failed, the warning in the flight log named the full address requested, with the access key in it: Apple's access key, the user's own API key and session for Google Maps, and the access token for MapBox. The flight log is the file people attach to bug reports, and a Google key is a paid, long lived credential. Every error and log line now shows these values as `REDACTED`, keeping the rest of the address, so tile coordinates can still be read. An answer XEarthLayer cannot read from Google's session service or Apple's bootstrap is no longer copied into the error, since it can hold the key or session: the error says where the answer stopped making sense.
- **Imagery is decoded as JPEG or PNG only** ([#443](https://github.com/samsoir/xearthlayer/issues/443)): every provider serves one of the two, but XEarthLayer was built with the image library's decoders for fifteen formats, and a downloaded tile was handed to whichever decoder its first bytes named. A body in WebP, GIF, TIFF or any of the other formats, from a provider or from a proxy, CDN or captive portal in between, reached a decoder nothing needed. Such a body is now refused before any decoder sees it, retried like an error page and, if every attempt answers the same, shown as a magenta square with a warning. Leaving the other decoders out also removes 48 libraries from the build. Imagery from every provider decodes exactly as before.

## [0.5.1] - 2026-12-04

### Added

#### Night lighting

- **Roads light up at night**: XEarthLayer's night lighting now draws chains of street lamps along the roads the simulator actually shows, read from the scenery X-Plane loads for each area, in the order `scenery_packs.ini` gives it: the roads of road overlays such as X-World Pro and of airport packs, with each pack's road exclusions honoured as X-Plane honours them. Global Scenery's own roads are not used: X-Plane draws the roads of only one base mesh per area, XEarthLayer's own wherever it serves night textures, so an area without road overlays has no road lights, as it has no roads in the simulator. Until now the lit streets were Laminar's city pattern rather than real roads, so close to the aircraft, where X-Plane's own 3D roads and lights take over, roads appeared where the night texture showed none, and roads across dark countryside appeared out of nothing. Motorways and main roads are lit, the roads X-Plane lines with street lamps, as a regular chain of lamps like the simulator's own rather than a continuous band; residential streets keep the city light around them, as X-Plane lights them with their houses rather than with lines of lamps. In towns the lamps sit on top of the city light, and between towns they stay faint. Their colour follows the city light around them, white where a neighbourhood is LED and soft amber where it is sodium. Roads are read when X-Plane loads an area, before its night textures are needed, and the roads of compressed overlays are kept in the night lighting disk cache, so each is decompressed once. Night lighting already saved on disk is generated again the first time it is needed, and again whenever the scenery packs that provide the roads change.
- **Night lighting reports how it is serving** ([#426](https://github.com/samsoir/xearthlayer/issues/426)): With `run --debug`, XEarthLayer logs a `Night lighting: summary` line every minute in which night textures were read: how each read was served (from memory, from the disk cache, generated, or dark) and how long it took, how long generation waited for its turn and how long it took, how often the memory and disk caches answered and why the disk cache missed, and which night textures were kept in memory only. These are the figures the next tuning of night lighting's caches and generation will be decided from.

#### macOS

- **macFUSE without the kernel extension** ([#210](https://github.com/samsoir/xearthlayer/issues/210)): On macOS, XEarthLayer now mounts its scenery through macFUSE's FSKit backend, which needs no kernel extension. A new Mac no longer has to boot into Recovery, lower its security and approve the kext. With macFUSE 5.3.3 or later, you turn "macFUSE (local)" on once under System Settings → General → Login Items & Extensions → File System Extensions. If X-Plane is on an external drive, you also give `/usr/libexec/fskitd` Full Disk Access, and the drive must have ownership turned on: FSKit only mounts on a folder you own, and on a drive that ignores ownership every folder belongs to user 99. XEarthLayer checks the drive at startup and stops with the command that turns ownership on, and before each mount it recreates its mount folder when the folder is empty, because a folder made while ownership was off keeps user 99 after ownership is turned back on. If macFUSE is missing, the startup check's hint now names the version and the external-drive step, and a failed mount lists the external-drive causes rather than only macFUSE's `os error 35`. See [macOS](docs/macos.md#installing-macfuse). Thanks to @zodiac1214, who built and flew the first FSKit mount, through fuse3 and XEarthLayer ([#357](https://github.com/samsoir/xearthlayer/pull/357)), and found the Full Disk Access step for external drives.

- **Diagnostics and the log report the macFUSE mount** ([#362](https://github.com/samsoir/xearthlayer/issues/362)): `xearthlayer diagnostics` has a new macFUSE section on macOS: the installed macFUSE version, whether the `MFMount` framework the FSKit mount needs is present, and, while XEarthLayer is running, its volume as the mount table shows it, served by FSKit or flagged when it is not. The log also records the volume and the macFUSE version once after mounting, so a flight log says what it was flown on, and warns if the volume does not appear in the mount table or appears without FSKit. See [macOS](docs/macos.md#checking-the-mount).

- **The installers carry the XEarthLayer logo**: The macOS installer packages show the XEarthLayer logo in the Installer's sidebar.

#### Network

- **Fewer connections for routers that drop out** ([#367](https://github.com/samsoir/xearthlayer/issues/367)): XEarthLayer downloads each scenery tile as 256 image chunks in parallel, with up to 1,024 requests in flight for the tiles X-Plane is waiting on and as many again for prefetch. Some home routers and modems cannot track that many connections and drop the whole network, as @Fshrink's modem and Wi-Fi did twice ([#353](https://github.com/samsoir/xearthlayer/issues/353)). The new `network.connections` setting sets every connection limit together, for imagery downloads, the connections kept open to the imagery servers, and package downloads alike: `max` keeps the limits of earlier versions and needs prosumer or enterprise network hardware (Ubiquiti, Cisco, Juniper, QNAP and the like), `high` opens 80% as many and is optimized for capable home routers (TP-Link, Netgear, Asus, Eero, Google, Wyze and the like), and `low` opens 65% as many, for older or low spec home routers with limited bandwidth. These levels come from field testing of where home routers start to drop out. **The default is `high`, so after upgrading XEarthLayer opens a fifth fewer connections than before**; to keep the old limits, run `xearthlayer config set network.connections max`. `xearthlayer setup` asks for the level as a new step 4 and warns when Max is chosen. See [Configuration](docs/configuration.md#network). Thanks to @Fshrink for reporting it and for the screenshots that followed.

#### GPU

- **The GPU encoder reports where its time goes** ([#419](https://github.com/samsoir/xearthlayer/issues/419)): With `texture.compressor = gpu`, the flight log gets a `GPU encode sample` line every minute in which tiles were encoded. It gives the time each tile spent waiting for the GPU worker, building its smaller levels, uploading to the GPU, compressing and reading back, how many tiles were waiting at most, and how many failed; `run --debug` adds a line per tile, and `run --profile` shows each stage in the trace. Reference figures from one laptop (its integrated Radeon and its laptop RTX 5070, not representative of most systems) are in the design document. See [GPU encoding](docs/dev/gpu-encoding-design.md#performance).
- **The GPU encoder also reports the GPU's own compute time** ([#476](https://github.com/samsoir/xearthlayer/issues/476)): Where the graphics driver supports GPU timestamps, the `GPU encode sample` line now also gives the time the GPU spent compressing each tile, apart from the time spent copying the tile to and from it. Measured this way on one laptop, the compression itself is a small part of each tile's time; the rest is work around it that the next GPU changes take on.

### Changed

#### Textures

- **Tiles are put together faster** ([#390](https://github.com/samsoir/xearthlayer/issues/390)): Each scenery tile is assembled from 256 downloaded JPEG images before it is encoded, and that step was mostly spent converting and copying pixels rather than decoding. The usual JPEGs are now decoded straight into the form the tile needs, into one buffer reused for the whole tile, and copied in whole rows, which takes assembly from about 43 ms to about 31 ms per tile on a typical imagery tile. The tiles are byte for byte the same: any image this fast path does not handle exactly, such as PNG imagery or a damaged JPEG, is decoded the way it was before.
- **Each scenery texture is encoded into one buffer of exactly its size** ([#392](https://github.com/samsoir/xearthlayer/issues/392), [#393](https://github.com/samsoir/xearthlayer/issues/393)): The encoder built each texture by appending its levels to a buffer that grew as it went, which copied each level and, for a 4096×4096 tile, ended as a 16 MiB block holding 10.7 MiB. It now sizes the texture before encoding and compresses each level straight into its place, with the CPU encoders (ISPC and software), and for night lighting textures. Encoding a tile takes about 1 to 1.5 ms less, with a quarter to a third fewer page faults. The unused part of the old block took address space rather than memory, so memory use barely changes, but the memory log's `mmap_mb` no longer counts each tile at half again its size. The textures are byte for byte the same. The GPU encoder is unchanged.

#### License

- **XEarthLayer is now licensed under the GNU General Public License, version 3 or later** ([#376](https://github.com/samsoir/xearthlayer/issues/376)): Releases up to and including 0.5.1-beta.2 were MIT and remain available under MIT; this and every later release are GPL-3.0-or-later. The GPL keeps XEarthLayer and the work built on it open, and lets XEarthLayer use GPL components such as the WinFsp crates a Windows port needs. Every past contributor agreed to the change: thank you, @dlicudi, @mmaechtel and @zodiac1214. Nothing changes in how XEarthLayer works: the `LICENSE` file, the crate and Linux package metadata, and the license the macOS installer shows now carry the GPL, and `xearthlayer --version` and `xearthlayer-publish --version` print the copyright and license notice.

#### Dashboard

- **The prefetch lane meter is labelled `Utilization` and shows its history** ([#355](https://github.com/samsoir/xearthlayer/issues/355)): The Prefetch System pane's meter shows how much of the prefetch lane is in use, from 0% at rest to 100% with every slot busy. It was labelled `Capacity`, which names the fixed size rather than the share in use; it now reads `Utilization`, aligned with the `Prefetch` row above it. Beside the meter a sparkline shows the lane's utilization over the last twelve seconds, one cell per second, each the average of that second, scaled against a full lane so a half-busy lane always draws at half height. The other panes' sparklines show the last twelve draws, 1.2 seconds at the dashboard's refresh rate, which is too short to read a trend from.

#### Night lighting

- **City light at night is closer to what you see from the air** ([#363](https://github.com/samsoir/xearthlayer/issues/363)): Cities lit by XEarthLayer were mostly sodium orange, with LED white only in some neighbourhoods. Seen from an airliner, most cities that have converted their street lighting read as a warm neutral white with a few amber districts. More of each city is now LED white, residential streets most of all (four in five neighbourhoods rather than under half), and the sodium districts that remain are a softer amber. The LED white itself is cooler (about 4000 K on residential streets and 4500 K downtown, as most conversions were), and the difference between continents is smaller, because European and American practice turned out to be closer than the old model assumed. No part of a city gets any dimmer: the whiter light is slightly brighter, because a less saturated light looks dimmer at the same strength. Distant towns also keep their light and colour: the smaller versions of each lit texture that X-Plane draws in the distance were made by averaging stored colour values, which lost up to three quarters of the light and most of the blue, so towns got dimmer and more orange the farther away they were. They are now averaged as light. Night lighting already saved on disk is generated again the first time it is needed.
- **Night textures are encoded about twice as fast** ([#439](https://github.com/samsoir/xearthlayer/issues/439)): After XEarthLayer generates a night texture it builds its smaller mipmap levels, dims the two that fade in, and compresses them. The first two steps now look their results up in tables instead of computing a power function and a rounding for every colour channel, and a texture the generator left entirely dark is no longer compressed at all, as it always compresses to zeros. Encoding a night texture now takes about half as long (13.5 ms down to 6.5 ms for a 1024 px texture on the laptop it was measured on), and a dark one almost no time. No byte of the textures changes, so night textures already saved on disk are kept.
- **The GPU encoder is about twice as fast** ([#424](https://github.com/samsoir/xearthlayer/issues/424), [#425](https://github.com/samsoir/xearthlayer/issues/425)): With `texture.compressor = gpu`, the GPU now builds each tile's smaller mipmap levels itself instead of the CPU building them and uploading every one, and the whole tile goes to the GPU in one step instead of thirteen. The GPU also starts on the next tile while the previous one finishes. On the laptop it was measured on, a tile X-Plane is waiting for is ready in about 9 ms instead of 17 (about three and a half times faster than encoding it on one CPU core), and the GPU encodes 120 to 135 tiles a second instead of 52 to 57. The textures are byte for byte the same.
- **The GPU encoder wastes less time and memory** ([#422](https://github.com/samsoir/xearthlayer/issues/422), [#423](https://github.com/samsoir/xearthlayer/issues/423)): With `texture.compressor = gpu`, a tile waiting for the GPU no longer holds a thread of its own, and a tile whose request was abandoned (X-Plane stopped waiting, or prefetch moved on) is no longer encoded if the GPU has not started it. The GPU worker keeps its buffers from one tile to the next instead of creating them for every tile, writes each finished tile straight into its final place instead of copying it, and no longer checks for work every 10 ms when idle, which took about 5 ms off a lone tile.
- **Night textures are generated about a tenth faster** ([#436](https://github.com/samsoir/xearthlayer/issues/436)): Giving a lit texel its colour, the amber of sodium street lights toned slightly whiter or the white of LED neighbourhoods, computed the same power functions over and over for each texel. Each texel's colour is now converted once, and the brightness of a colour in bytes is looked up in a table. On 99 real textures this took the colour step from 71.5 ms to 43.7 ms per texture and the whole generation from 284 ms to 256 ms, on the laptop it was measured on. No byte of the textures changes, so night textures already saved on disk are kept.
- **Night textures are generated in about half the time** ([#437](https://github.com/samsoir/xearthlayer/issues/437), [#438](https://github.com/samsoir/xearthlayer/issues/438)): For every texel of a night texture, XEarthLayer looked up the city's light classes, its brightness and the pattern of street lights, repeating work its neighbours had just done. That work is now prepared once per texture, and texels far from any city or with no light skip it. On the laptop it was measured on, a 1024 px texture went from about 335 ms to 180 ms. No byte of the textures changes, so night textures already saved on disk are kept.
- **Encoding a night texture takes a sixth of the memory** ([#440](https://github.com/samsoir/xearthlayer/issues/440)): XEarthLayer built every smaller mipmap level of a night texture before compressing any of them, and held them all at once, twice over: 24 MiB for each 1024 px texture being encoded, with up to four encoding at a time. It now builds each level from the one before it in place, and compresses it before building the next, so an encode holds about 3.7 MiB. No byte of the textures changes, so night textures already saved on disk are kept.
- **The ground right around the aircraft is lit by X-Plane's own lights again**: Since 0.5.1-beta.1, on the textures nearest the aircraft, XEarthLayer's lit layer was drawn under X-Plane's 3D scenery at a twelfth of its light, street lamps included. Up close those lamps were too coarse and too far from where X-Plane puts its own road lights, which broke the scene. That nearest level is black again, as it was in 0.5.0, so the lit layer fades to a quarter of its light as you close in and then leaves the ground beneath you to X-Plane's 3D lights. Night lighting already saved on disk stays valid, and the nearest textures no longer cost extra generation time or memory.
- **Night textures stay in memory through a scene load** ([#432](https://github.com/samsoir/xearthlayer/issues/432)): X-Plane reads a night texture's small levels first and comes back for larger ones later, and most textures never need their largest level. The night lighting memory cache held each texture whole, so the several hundred new textures of a scene load pushed out the ones X-Plane was still reading. On a test flight, every scene load evicted 340 to 1,300 textures within a minute, and for several minutes afterwards a quarter to a half of night texture reads went back to the disk cache. The cache now keeps a texture's small levels and its largest level apart, and a largest level is kept only once X-Plane reads it. Its size now follows `cache.memory_size`: night lighting takes 15% of it, at least 192 MB for small levels and 40% of the share for them above that, and the rest of the share for largest levels. With an 8 GB memory cache, that is about 515 MB of small levels and 773 MB of largest levels, out of the 8 GB. Below about 1.7 GB, where 15% is less than 256 MB, night lighting keeps 256 MB on top of the memory cache, as before: 192 MB of small levels, about 1,100 textures, and 64 MB of largest levels. Over the Bay Area, X-Plane read the largest level of 623 of 1,197 night textures, so a fixed 256 MB was too small for a city scene. At most 16 night textures wait to be written to the disk cache at once, and each is written without an extra copy. No byte of the textures changes, so night textures already saved on disk are kept.
- **Night textures are ready sooner when scenery loads** ([#433](https://github.com/samsoir/xearthlayer/issues/433)): XEarthLayer generated a night texture only when X-Plane first read it, a few at a time, in the order the reads arrived. On a test flight, a read in a scene load waited up to a second, mostly for its turn rather than for the work itself. A night texture is now generated as soon as XEarthLayer has told X-Plane it has light, which X-Plane asks before it reads. When textures are waiting, the ones X-Plane is reading go first, and the nearest of those first. Early generation always leaves a thread free for X-Plane's reads, and it pauses while X-Plane is waiting for a scenery tile, as prefetch does. Generation runs on the same number of threads as before. With `run --debug`, the `Night lighting: summary` line now also reports the wait for each kind of generation and what became of the textures generated early.
- **Night textures below zoom 16 are generated at most 2048 px wide** ([#431](https://github.com/samsoir/xearthlayer/issues/431)): Night lighting keeps its detail the same size on the ground at every zoom level. So a night texture at zoom 14 or below was generated at 4096 or 8192 px, up to 64 times the work and memory of a zoom 16 texture. Its top level, which X-Plane loads for the textures nearest the aircraft, could take about 170 MB of video memory. These textures are now generated at most 2048 px wide, so on them the lit layer starts farther from the aircraft. Their road lights are drawn at twice that size and averaged down, so lamps stay points of light rather than spreading into thick lines. None of the library's packages has night lighting below zoom 16 today; packages built with lower zoom levels will. Zoom 16 and above are unchanged. Night textures already saved for the lower zooms are generated again.

#### FUSE

- **fuse3 is updated to 0.10.0** ([#155](https://github.com/samsoir/xearthlayer/issues/155)): XEarthLayer's fork of the fuse3 crate now follows the upstream 0.10.0 release, which includes the configurable FUSE kernel limits XEarthLayer contributed earlier this year. The fork now carries only macOS work that upstream has not taken yet: the transport for macFUSE's FSKit backend and the fixes it needed. Nothing changes in how scenery is mounted or served on Linux.

### Fixed

#### Imagery

- **Distant terrain no longer turns darker**: Each texture's smaller levels, which X-Plane shows for terrain further away, were built by averaging the stored colour values, which loses light wherever neighbouring pixels differ: black beside white became a dark grey with a fifth of the light instead of half. Towns, rock, coastlines and snow therefore grew darker and flatter towards the horizon, towns by 1.5 percentage points of brightness on average and up to a fifth at the fourth level. The levels are now averaged as light. Forests, fields and water look as before. Tiles already in the disk cache keep their old levels until they are replaced. To have them rebuilt as they are next needed, delete the `dds` folder of your provider in the cache directory while XEarthLayer is not running: the tiles are built again from the downloaded imagery still in the cache, and only what is missing there is downloaded again (`xearthlayer cache clear` deletes the downloaded imagery too).

#### Packaging

- **The `.deb` installs on Ubuntu 26.04 and Debian 13** ([#353](https://github.com/samsoir/xearthlayer/issues/353)): The package required `libfuse3-3`, the libfuse runtime library, which these releases replace with `libfuse3-4`, so `apt` refused to install it. XEarthLayer never used that library: it talks to the kernel's FUSE device itself and only runs `fusermount3` to mount without root. The package now requires `fuse3`, which provides `fusermount3` on every Debian and Ubuntu release, as the RPM and Arch packages already did. Thanks to @Fshrink for the report and to @karlrado for working out the cause and the workarounds.

#### Dashboard

- **The latency line shows the last few minutes, not the worst of the flight** ([#481](https://github.com/samsoir/xearthlayer/issues/481)): The Scenery System pane's latency line gave the median, 95th percentile and longest wait for the tiles X-Plane waited on over the whole session, with the session's timeouts and cached share, so on a flight where prefetch kept up it showed the cold start's waits for the rest of the flight, and stayed red. It now describes the last five minutes: the figures, their colour and the cached share are those of the waits and requests in that time. When nothing waited in it, the line reads `none waited in 5 min (last 40 min ago)` in green. Timeouts are amber only while they are in the window; after that the session's count stays, in grey, as `1 timeout (session)`. Before the first wait the line is as it was. The flight log's `Prefetch sample` lines are unchanged.
- **The running job count is no longer always 0** ([#368](https://github.com/samsoir/xearthlayer/issues/368)): The headless status line (`Tiles: N completed, M running`), the panic report and the telemetry summary showed no jobs at work even during a scene load, because no job ever reported that it had started. The executor now reports each job when it starts and when it leaves, done, failed or killed, so the count is the number of tiles being generated right now, in the demand and prefetch lanes together. Jobs still queued or held back while X-Plane is waiting are not counted. The label reads "running" instead of "active".
- **The display server's refusal no longer bleeds into the dashboard** ([#358](https://github.com/samsoir/xearthlayer/issues/358)): In a shell with `DISPLAY` set but no usable `XAUTHORITY`, such as a tmux server older than the desktop session, `xearthlayer run` printed "Authorization required, but no authorization protocol specified" at launch and the line then corrupted the dashboard, and `xearthlayer diagnostics` printed it three times under its GPU section. The line is the X server's reason for refusing a connection, written by libxcb straight to the terminal; the connections came from the Vulkan stack during GPU enumeration (Mesa's device-select layer and the NVIDIA driver open the display when one is named), not from anything XEarthLayer asked for. XEarthLayer never presents to a display and chooses its own adapter, so it now removes `DISPLAY` and `WAYLAND_DISPLAY` from its own environment before anything else runs, which also spares enumeration the display round trips. Separately, while the dashboard is up, stderr is pointed at the flight log, so a warning from any library that writes to it, or a panic message, lands in the log instead of on the screen; the terminal gets it back when the dashboard closes.

#### Cache

- **Switching imagery provider no longer builds tiles from the old provider's imagery** ([#398](https://github.com/samsoir/xearthlayer/issues/398)): Encoded tiles were already kept per provider, but the downloaded imagery chunks they are built from were shared by every provider. After switching provider, a tile that had to be built again was made from the previous provider's chunks, or from a mix of both providers with visible seams, and then kept under the new provider. Each provider now keeps its own chunks, beside its tiles. The shared chunks from earlier versions cannot be told apart by provider, so XEarthLayer deletes them in the background the first time it starts; the only cost is downloading those chunks again when they are needed.
- **`xearthlayer cache clear` deletes only the cache** ([#399](https://github.com/samsoir/xearthlayer/issues/399)): It deleted everything in the cache directory, which by default also holds the scenery indexes (so the next start rebuilt them) and the package manager's download folder, including a package being installed at that moment. It now deletes only the cached tiles, imagery chunks and night lighting textures, and only folders that hold nothing but cache files, so pointing `cache.directory` at a folder with other things in it is safe. It refuses, and deletes nothing, while `xearthlayer run` is running or a package install, update or removal is in progress. `xearthlayer cache stats` counts the same, per provider and tier.
- **A tile no longer keeps a magenta square for good after a bad server answer** ([#388](https://github.com/samsoir/xearthlayer/issues/388)): When the imagery server, or a proxy, CDN or captive portal in between, answered a request for an imagery chunk with something that was not an image, such as an error page, the answer was saved to the chunk cache. The tile was then rebuilt from it with a magenta square, cached that way, and rebuilt the same way after every eviction, until `xearthlayer cache clear`. Such answers are now retried like a failed download and never saved, a tile with any chunk that is not a 256×256 image is shown but not kept, and bad chunks already in the cache are removed the first time they are used, so the square is gone the next time X-Plane loads the tile. Imagery chunks of the wrong size are now painted magenta like unreadable ones, rather than cropped or left part empty.
- **`xearthlayer run --no-cache` works** ([#400](https://github.com/samsoir/xearthlayer/issues/400)): The option printed "Cache: Disabled" but every cache stayed on. It now turns off the disk cache for that session: no tile, chunk or night lighting cache is read or written, so a session starts as if the disk cache were empty and leaves it as it was. The memory cache stays on, because serving scenery to X-Plane depends on it. Prefetch is off with it, since prefetched tiles would reach only the memory cache and be dropped long before they are flown over, and `--airport` cannot be combined with it, for the same reason. The startup line and the dashboard say the disk cache is off.
- **`xearthlayer run --no-prefetch` works**: The option only removed a line from the startup output; prefetch ran whenever `prefetch.enabled` was on. It now turns prefetch off for that run, and the startup output says why prefetch is off.
- **Settings outside their range in `config.ini` are refused** ([#401](https://github.com/samsoir/xearthlayer/issues/401)): Only `xearthlayer config set` checked a setting's range; `config.ini` edited by hand was read as written. For `cache.dds_disk_ratio`, a value such as `1.5` made a development build crash at startup and made a release build give the chunk cache an unlimited budget, so it was never cleaned up and could fill the disk, and a negative value made XEarthLayer delete its encoded tiles every minute. Every setting with a range (the cache ratio, the prefetch box and timing settings, the FUSE limits, night lighting brightness) is now checked when the file is read, by the same rule as `config set`, with a message naming the setting and its range. One former default is outside its range: `prefetch.box_extent = 6.5`, the default before 7.0, is read as 7.0, and `xearthlayer config upgrade` rewrites it.
- **A configuration file that cannot be read is no longer replaced with defaults**: `xearthlayer config set`, `config get`, `config list`, `init`, `cache`, `migrate`, `scenery-index` and the package commands treated a `config.ini` they could not parse as if it held the defaults. `config set` and `init` then saved those defaults over the whole file, losing every other setting, and the package and cache commands acted on the default directories instead of the configured ones. They now stop with a message naming the file and the setting to correct, and change nothing.
- **A tile that finishes just as X-Plane's request times out is kept** ([#385](https://github.com/samsoir/xearthlayer/issues/385)): When X-Plane stopped waiting for a tile, its encode still ran to the end, and the finished tile was then thrown away, so X-Plane's next request for it paid for the download and encode again. A complete tile is now kept in the memory and disk caches even when its request has timed out, so the next request is a fast cache hit. Nothing new is cached while XEarthLayer is shutting down, and tiles with missing imagery are still never cached. The count of encodes in flight in the memory log also stopped creeping up after timeouts: a cancelled, failed or crashed encode now leaves it.

- **Two writes of one disk cache entry no longer spoil each other**: When the same tile or night texture was written to the disk cache twice at the same moment, both writes used one temporary file. One could then cut the other short, and the entry was discarded on its next read and built again. Each write now has a temporary file of its own. A temporary file left behind by a crash is removed at the next start.

#### Textures

- **Distant scenery keeps the light of the scenery up close** ([#394](https://github.com/samsoir/xearthlayer/issues/394), [#467](https://github.com/samsoir/xearthlayer/issues/467)): X-Plane draws distant terrain with the smaller mipmap levels of each scenery texture, and each level is built by averaging squares of four pixels of the one above. That average was wrong in two ways, and both made every level darker than the one above it. It was rounded down, which cost three eighths of a brightness step per level, out of 255. And it averaged the stored pixel values, which are not proportional to light: a bright roof beside a dark shadow averaged to less light than the two give together. The loss built up with distance and was largest where light and dark mix, in towns, on rock and along coasts: on 40 tiles of the San Francisco Bay Area, an eighth of the light was gone by the eighth level, and up to a quarter on some tiles. Levels are now averaged in linear light and rounded to the nearest value (an exact half goes to the even neighbour), so every level keeps the light of the tile to within 0.3%, with the CPU encoders and the GPU alike. Distant towns and hills look lighter and more detailed; forest, fields and water look as before. The correct average costs more to compute: about 13 ms per 4096 px tile on one core of a Ryzen 7 9800X3D instead of about 5 ms, about 7% of the CPU time it takes to build a tile. Building each level a row at a time ([#389](https://github.com/samsoir/xearthlayer/issues/389)) and in place over the one before pays part of that, and with `texture.compressor = gpu` the GPU builds the levels itself. Tiles already in the disk cache stay valid and are replaced as the cache renews them, so for a while a new tile beside an old one may look lighter at long range; `xearthlayer cache clear` rebuilds every tile at once. Thanks to @mmaechtel, who measured the loss, wrote the fix and made it fast ([#458](https://github.com/samsoir/xearthlayer/pull/458)).

#### Night lighting

- **Night lighting is saved to disk again after a problem with X-Plane's lit art** ([#435](https://github.com/samsoir/xearthlayer/issues/435)): One unreadable or unusable lit texture or terrain file in X-Plane's installation stopped every night texture from being saved to the disk cache for the rest of the session, and a file XEarthLayer cannot use stopped it in every session, so night lighting was generated again on every flight. Now a file that cannot be read is tried twice more before it is given up on, so a passing disk error no longer leaves a class of city light dark for the whole flight. Only the night textures that actually use a file given up on are kept out of the disk cache, and with `run --debug` the log names the file. A file XEarthLayer cannot use leaves its class of light dark as before, and the textures drawn with it are saved as usual.
- **Night textures just generated are kept in memory** ([#387](https://github.com/samsoir/xearthlayer/issues/387)): Once the night lighting memory cache was full, a texture XEarthLayer had just generated could be dropped again almost at once, in favour of textures read more often, and X-Plane's next read of it, a few seconds to tens of seconds later, had to fetch it from the disk cache or generate it again. The cache of night lighting recipes behaved the same way. Both now keep what was used most recently. The scenery tile memory cache keeps its behaviour, which suits it: it is filled by prefetch with many tiles read only once, and is now documented as such.

#### FUSE

- **A recoverable error no longer takes the scenery away** ([#418](https://github.com/samsoir/xearthlayer/issues/418)): When anything inside XEarthLayer panicked, its panic handler unmounted the scenery before anyone knew whether the panic would be caught. Almost every panic during a flight is caught, in one tile's download, decode or encode, in night lighting generation or in the GPU encoder, and XEarthLayer carried on with its dashboard up but serving nothing: X-Plane saw an empty scenery folder until XEarthLayer was restarted. The panic handler now only writes its report to the flight log, and the scenery is unmounted only when XEarthLayer is really ending, as `xearthlayer run` exits. Thanks to @mmaechtel, who caught before it shipped that this change had lost the `All services initialized` startup line their launcher waits for, and fixed it ([#457](https://github.com/samsoir/xearthlayer/pull/457)).
- **A failure during startup under the dashboard no longer hangs with the scenery mounted** ([#418](https://github.com/samsoir/xearthlayer/issues/418)): A panic while `xearthlayer run` was starting up under the dashboard (mounting, building the scenery index, starting prefetch) left the loading screen up forever, deaf to Ctrl+C. It now ends `run`, which unmounts and exits.
- **A GPU that fails mid-flight no longer stops scenery from loading** ([#420](https://github.com/samsoir/xearthlayer/issues/420), [#464](https://github.com/samsoir/xearthlayer/issues/464)): With `texture.compressor = gpu`, a GPU that was lost (a driver reset), hung or crashed stopped every later tile from being built for the rest of the session, with nothing on the dashboard to say why. XEarthLayer now switches to the CPU encoder (ISPC) for the rest of the session: tiles already waiting for the GPU are encoded on the CPU instead of failing, the log records the reason once, and the dashboard's Status pane shows `GPU failed, encoding on CPU (ISPC)` with it. A tile that takes more than 2 seconds, or fails, counts against the GPU, and three in a row switch it off; a tile that has waited more than 2 seconds for the GPU is encoded on the CPU straight away, so a slow GPU can no longer keep X-Plane waiting until a tile times out. XEarthLayer can also exit when the GPU hangs. A tile waiting for the GPU while it stopped could wait forever; it is now always answered (thanks to @mmaechtel, who found and fixed this in #459).
- **Night lighting at the antimeridian and between differently built recipes** ([#434](https://github.com/samsoir/xearthlayer/issues/434)): Night textures at the 180° meridian, in Fiji and the Aleutians for example, now read the night recipe and the roads of the area across the line, where they stopped at it. Each area's night recipe is now read at its own resolution and brightness scale, so neighbouring night textures can no longer disagree along their shared edge when recipes differ; every recipe published today is built the same way, so no existing texture changes. Reads of the levels X-Plane never shows no longer allocate memory.
- **Night lighting no longer leaves road-lit areas dark when roads are slow to read** ([#427](https://github.com/samsoir/xearthlayer/issues/427), [#428](https://github.com/samsoir/xearthlayer/issues/428), [#429](https://github.com/samsoir/xearthlayer/issues/429)): When X-Plane asks whether a night texture has any light, XEarthLayer may wait for the roads of the area to be read from the scenery. A city lit by its recipe no longer waits for its roads at all. An area lit only by its roads could stay dark for the whole session when reading its roads had to queue behind other areas; the wait now starts when the reading does, up to 5 seconds in all. A night texture generated just after its roads timed out now picks up roads that arrived while it was waiting its turn. Saving road data to the disk cache no longer holds up the night textures X-Plane is waiting on.
- **A scenery update mid-session no longer mislabels night lighting saved to disk** ([#430](https://github.com/samsoir/xearthlayer/issues/430)): If a road overlay was updated while XEarthLayer was running, night textures drawn from the old roads could be saved under the new file's identity and served in later sessions. They are now kept in memory only, and the next session draws them from the new roads.
- **With the GPU encoder, tiles X-Plane is waiting for no longer queue behind prefetch** ([#421](https://github.com/samsoir/xearthlayer/issues/421)): With `texture.compressor = gpu`, every tile from both X-Plane's requests and prefetch went into one queue for the GPU, so a tile X-Plane was waiting for could sit behind a dozen prefetch tiles. The GPU now takes the tiles X-Plane is waiting for first, so one of them waits at most for the prefetch tile already being encoded.
- **Panic reports no longer garble each other** ([#461](https://github.com/samsoir/xearthlayer/issues/461)): When two threads panicked at once, their reports in the flight log were written piece by piece and mixed together, separating a message from its label. Each report is now written whole.
- **The library's tests no longer crash on Linux with an NVIDIA GPU** ([#460](https://github.com/samsoir/xearthlayer/issues/460)): `cargo test` and `make pre-commit` crashed with SIGSEGV in about a third of runs when the GPU tests enumerated adapters in parallel, which the Vulkan loader and the NVIDIA driver do not survive. Every enumeration now uses one wgpu instance, one at a time. `xearthlayer run` was not affected. Thanks to @mmaechtel.
- **The first tile timeout no longer stalls other requests** ([#386](https://github.com/samsoir/xearthlayer/issues/386)): The magenta texture XEarthLayer serves for a tile it could not produce in time was built the first time it was needed, by encoding a full 4096×4096 image on a thread that also serves X-Plane's file requests, while other failing requests waited for it. It is now built once at startup from a single repeated colour block, in a few milliseconds. It looks and is exactly the same.

#### Prefetch

- **Prewarming an airport covers the edge of its area** ([#494](https://github.com/samsoir/xearthlayer/issues/494)): `xearthlayer run --airport` chose the tiles to prepare by whether a tile's centre was inside the area around the airport. X-Plane loads every texture that scenery uses, including those lying across the area's edge with their centre just beyond it, so a strip of tiles along one or more edges was left to be downloaded during the scene load: 30 tiles at KPSP, 98 around Toulouse. A tile is now prepared when any of its ground is inside the area. Checked against the textures named in the installed scenery around seven airports on five continents, none is missed. Prewarm also no longer opens every terrain file of every installed package to find its tiles: it reads their names only.

#### GPU

- **Game overlays such as MangoHud no longer run inside XEarthLayer** ([#397](https://github.com/samsoir/xearthlayer/issues/397)): The Vulkan driver loader adds every enabled "implicit layer" to any program that uses Vulkan, and XEarthLayer uses it whenever it looks for GPUs: at startup with the GPU encoder, in `xearthlayer diagnostics` and in `xearthlayer setup`. Implicit layers are mostly overlays and capture tools made for games. With MangoHud turned on for the whole system (`MANGOHUD=1`, a common setting on gaming distributions), its overlay ran inside XEarthLayer and could abort it with `double free or corruption`. XEarthLayer draws nothing on screen and chooses its own GPU, so it now tells the loader to load no implicit layers, by setting `VK_LOADER_LAYERS_DISABLE=~implicit~` for itself before anything else runs. If you have set `VK_LOADER_LAYERS_DISABLE` yourself, your value is kept. The GPUs XEarthLayer can choose from are unchanged.

#### macOS

- **Signed releases can mount through FSKit** ([#369](https://github.com/samsoir/xearthlayer/issues/369)): XEarthLayer's macOS releases are signed with Apple's hardened runtime, which by default refuses to load a library signed by another developer. Mounting through FSKit loads macFUSE's `MFMount.framework`, so a signed release could not mount at all. The error was `MFMount.framework could not be loaded (... have different Team IDs)`, and its hint wrongly suggested updating macFUSE. The `xearthlayer` binary is now signed with the one exception that allows the load, `com.apple.security.cs.disable-library-validation`. `xearthlayer-publish`, which never mounts, keeps the full protection.

#### Stopping XEarthLayer

- **Ctrl+C while `xearthlayer run` is starting no longer leaves the scenery mounted**: `run` only began listening for Ctrl+C, SIGTERM and SIGHUP once startup had finished, several seconds after the scenery appeared in X-Plane's Custom Scenery folder while the scenery index was built. A Ctrl+C in that window ended the process on the spot and left the mount behind with nothing serving it, on Linux and macOS. `run` now listens from the start: a signal during startup is remembered, and XEarthLayer unmounts and exits as soon as startup completes.
- **Ctrl+C on macOS no longer leaves the scenery mounted** ([#369](https://github.com/samsoir/xearthlayer/issues/369)): With macFUSE's FSKit backend, Ctrl+C could interrupt the call that waits for X-Plane's next file request. XEarthLayer took the interruption for a failed read and stopped serving before it unmounted, logging `read from /dev/fuse failed Interrupted system call` and exiting with an error, which left a mount behind that nothing served. An interrupted wait is now resumed, so XEarthLayer unmounts and exits normally.

### Removed

#### macOS

- **The macFUSE kernel extension backend and `fuse.macos_backend`** ([#369](https://github.com/samsoir/xearthlayer/issues/369)): macOS mounts the scenery through macFUSE's FSKit backend only. XEarthLayer no longer uses macFUSE's kernel extension, so an existing install whose kext is approved but whose file system extension is off no longer mounts: it needs macOS 15.4 or later, macFUSE 5.3.3 or later, and "macFUSE (local)" turned on under System Settings → General → Login Items & Extensions → File System Extensions (see [macOS](docs/macos.md#installing-macfuse)). With nothing left to choose, the `fuse.macos_backend` setting is gone: a config file that still has it loads as before, and `xearthlayer config upgrade` removes the line. The installer package and the Homebrew cask now refuse a Mac older than macOS 15.4 (the cask, which states major versions only, asks for Sequoia); the publishing tools still install on macOS 12 or later.

#### Textures

- **BC3 texture compression, `texture.format` and `run --dds-format`** ([#395](https://github.com/samsoir/xearthlayer/issues/395)): XEarthLayer now encodes BC1 textures only. Choosing BC3 never produced usable scenery: XEarthLayer checks every tile against the BC1 size before serving it, so each BC3 tile was replaced by the magenta placeholder, while the imagery was still downloaded and encoded at full cost. No working installation changes. Making BC3 work is not worth it: a BC3 tile is twice the size of a BC1 tile for an alpha channel that opaque satellite imagery does not use, and video memory is what runs out first. With nothing left to choose, the `texture.format` setting is gone: a config file that still has a `format` line under `[texture]` loads as before and the line is ignored, and `xearthlayer config upgrade` removes it. The `--dds-format` option of `xearthlayer run` is removed.

## [0.5.0] - 2026-11-01

### Added

#### Package management

- **A package manager in the terminal**: `xearthlayer packages` with no subcommand now opens a full-screen package manager in place of the command help. Three of its tabs cover what the commands did one at a time: Local lists the installed packages with their size and whether the library has a newer version, Library lists everything on offer with its status and a type filter, and Progress shows each queued job as it downloads, extracts and installs. A spinner shows while the lists are read, marked rows are cyan, and the detail pane names the package's continent. Mark rows with Space (or `a` for all), then press `i` to install, `u` to update or `d` to delete; the marked rows are used, or the selected row when none are marked. Installs and deletes ask for confirmation first, and with `auto_install_overlays` on an ortho install brings its overlay. Jobs run on the same install queue as the commands, so downloads still run ahead of installs, and queuing a job never leaves the tab you are on. `c` cancels the selected job, `C` all of them, and `?` shows every key. Quitting with jobs running cancels them first, and a signal from outside is handled as the commands handle it (exit status 130 for SIGINT, 143 for SIGTERM, 129 for SIGHUP), with the terminal restored. Without a terminal, `xearthlayer packages` still prints the command help. `xearthlayer setup` now offers to open the package manager when it finishes, and its next steps lead with it.

  While `xearthlayer run` is active a banner says so, and the package manager follows the same rules as the commands: see **Package commands detect a running `xearthlayer run`** under Fixed.

- **Package settings in the package manager** ([#336](https://github.com/samsoir/xearthlayer/issues/336)): A fourth tab, Settings, lists the `[packages]` settings of `config.ini` with their values, or their defaults when unset, and the help text of each beside it. Enter edits the selected setting and Enter again saves it, after the same check `xearthlayer config set` makes; Esc cancels, and true or false settings flip with Space or the arrow keys. A saved setting applies at once: the next job uses it, and a new library URL or install location reloads its tab. The tab is read-only while `xearthlayer run` is active or a job is queued or running. The help text now has one source for the tab and the comments `config.ini` is created with, which are rewrapped as a result. Saving the configuration, from the tab or from `xearthlayer config set`, now writes a temporary file and renames it over `config.ini`, so an interrupted save can no longer leave a truncated file.

- **Package downloads no longer wait for installs** ([#292](https://github.com/samsoir/xearthlayer/issues/292)): A command that installs or updates several packages used to download a package, install it, and only then start the next download, so the network sat idle during every install. Packages now download one after another without waiting, while a second stage installs them in order, one at a time, so a batch takes about as long as its downloads. Downloaded packages wait on disk for their turn, and a download starts only when the free temporary space can hold the parts of the package installing plus every package waiting behind it; otherwise it waits for an install to finish. Packages now extract straight to where they install, read from their verified parts with no joined archive, so a package is written once even when the temp folder is on another disk, and the temp folder needs about one download's worth of space per package, down from up to four. The disk check covers both disks and counts the packages installed earlier in the batch, so a package that would not fit is refused before it downloads, where before it could fail during extraction. The extracted size is an estimate (three times the download), so on a tight disk an update can be refused that would have fitted. A refused package fails on its own, and the rest of the batch continues, where earlier a single such package refused the whole batch.

  Ctrl+C now cancels cleanly: downloads stop, temporary files are removed, and a package being replaced keeps its old version. A second Ctrl+C, a system shutdown, `kill` or closing the terminal quits at once, and the next package command removes anything an interrupted one left behind. A package folder is replaced by renaming the old version aside first, so it is always either the old version or the new one. Only one package command runs at a time.

- **Partial region codes select a group of packages** ([#293](https://github.com/samsoir/xearthlayer/issues/293)): The world rebuild splits the old continental packages into smaller regions with descriptive codes such as `NA-CANADA-WEST` and `AS-RUSSIA-EAST`. That made targeting one area easier but the CLI more tedious, because installing Canada meant typing two full codes and North America five, and the only shorthand was `--all` on `update`, which selects every package on Earth. `packages install`, `update`, `remove` and `info` now accept the start of a code and act on every package it selects, ignoring case: `NA` is all of North America, `NA-CANADA` both halves of Canada. A code that selects one package behaves exactly as before, so existing command lines and scripts are unaffected. When a code selects several, the matches are listed and confirmed before anything is downloaded, and one failed install no longer stops the rest of the batch. A code that selects nothing now lists the codes that would have worked, taken from the library for `install` and from the installed packages for the other three. `install` and `remove` also take several codes at once (`packages install NA-CANADA AF`) and act on everything any of them selects as one batch, stopping before any work if one of them selects nothing, and `--all` selects every package of the chosen type: the whole library for `install`, everything installed for `remove`. `install --all` treats each package as if it had been named, so packages already installed at the library's version are reported as already installed.

  `remove` validates the whole selection before deleting anything, so a batch that cannot be removed in full removes nothing rather than deleting some packages and then failing, and one confirmation covers the set. `--force` skips that confirmation but not the validation. Because a full code is also the start of every longer one, `EU` selects `EU`, `EU-WEST` and `EU-EAST` together; while both generations of a region are installed, the shorter one cannot be removed on its own.

#### Scenery

- **Night lighting for ortho scenery** ([#302](https://github.com/samsoir/xearthlayer/pull/302)): X-Plane 12 lights its terrain at night through the terrain type, and ortho scenery replaces those terrain types with its own, so cities on ortho scenery went dark at night wherever autogen lights did not reach. Packages built by OXO now carry a night recipe for each 1° tile in a `night/` folder: which Laminar urban and industrial terrain covers each part of the tile, and how bright the ground is at night according to NASA's Black Marble annual night lights (VJ146A4, from VIIRS on NOAA-20; the full citation is in [configuration.md](docs/configuration.md)). XEarthLayer turns each recipe into the `_LIT.dds` textures X-Plane asks for, on your machine, from the lit art in your own X-Plane installation. That art cannot be redistributed, so no package carries it. Lit textures are served through the same FUSE mount as the ortho textures, on a separate path that never touches the download executor.

  Each texel is computed from its ground position alone, so neighbouring textures and different zoom levels agree at their edges. Class edges are soft, the Laminar street pattern is laid with stochastic tiling so it does not visibly repeat, and the VIIRS brightness scales the light. Some neighbourhoods, in patches of about 400 m, are lit with white LED street lighting instead of sodium orange: more often downtown and in industrial areas than in suburbs, at a share and colour temperature set by the package's region (warmer in Europe, Asia and Oceania, cooler in the Americas and Africa). An LED texel is never dimmer than the sodium texel it replaces. The lit layer dims in two steps close to the aircraft, to a quarter of its light under X-Plane's own 3D lights, at the same distance at every texture quality setting. Very dim texels are encoded black, and compressed blocks that would show dim lamps and town lights lavender, pink or green are repaired after compression, which removed almost all such texels in our measurements; flight testing is still the check. X-Plane uploads about 2.8 MB for a ZL16 lit texture whatever the setting.

  A lit texture costs about 150 ms of CPU to generate, on its own small set of permits apart from the ortho executor. Results are cached in memory (256 MB) and on disk under `{cache_dir}/night/`, which takes 5% of `cache.disk_size` before the DDS and chunk split. Every disk entry carries a fingerprint of what it was built from (the generator version, `night.brightness`, your Laminar art, and the recipe files with the region of the package each came from), so an X-Plane update, a package update or a brightness change regenerates the affected textures without a cache clear.

  Night lighting is on by default (`night.enabled`). Setting it to `false` serves every lit texture as a 152-byte black texture and reserves no disk cache. `night.brightness` (0.5 to 1.5) scales the light. Packages built without night lighting are unaffected, because their terrain names no lit texture and X-Plane never asks for one, but while night lighting is on the 5% disk share is reserved whether or not any installed package carries recipes. The publisher copies OXO's `yOrtho4XP_Night/` recipes into a package's `night/` folder.

- **SimHeaven X-World Pro support** ([#213](https://github.com/samsoir/xearthlayer/issues/213)): X-World Pro covers the same ground as XEarthLayer's overlays, so users of both had to switch every XEarthLayer overlay off by hand with `packages.disable_overlays`, which is worldwide and so also removes overlays on continents X-World Pro does not cover, and had to order `scenery_packs.ini` correctly themselves with nothing to tell them when it was wrong. XEarthLayer now detects X-World Pro in `scenery_packs.ini`, whether its folders were copied or symlinked into Custom Scenery, and works out which continents are active. With `packages.xworld_pro` on, it leaves its own overlays out of the consolidated overlay folder for those continents, chosen by the first segment of each package's region code, and for every package when the whole planet is active.

  Three preflight checks run on every start. One records the continents it found in the log, and warns only when the setting is on but X-World Pro is missing, has no continent enabled, or `scenery_packs.ini` cannot be read. One requires XEarthLayer's entries to load after every X-World Pro layer, and when they do not, names the topmost enabled XEarthLayer entry and the lowest enabled X-World Pro layer with line numbers and offers to stop or continue (it continues with a warning when there is no terminal). One warns about the ortho `library.txt`, `_O4XP-Mesh` and `_XP12-Mesh` variants, missing install links into X-Plane's `Resources`, and entries that point at missing folders. `xearthlayer setup` has a new step that finds X-World Pro, asks whether to give it priority, and explains how to install it alongside ortho scenery. XEarthLayer only advises: it never edits `scenery_packs.ini`, X-World Pro or X-Plane. `packages install`, `update` and `remove` leave the same continents out when they rebuild the overlay folder. Nothing changes until `packages.xworld_pro` is on, and with it off a one-line hint appears when X-World Pro is installed. See [x-world-pro.md](docs/x-world-pro.md).

#### Dashboard, setup and configuration

- **A Status pane on the dashboard**: A new pane at the bottom shows X-Plane's current frame rate, read from the Web API while X-Plane is connected, and whether three key features are actually working this session. Each line reports what the service selected and resolved at start, not what the configuration asked for. The frame rate has a green check above 30 fps, an amber `!` from 20 to 30 and a red dot below 20, with the number in the same colour. The Tile Processing Engine line names what encodes textures, coloured by kind: `Software` red, `ISPC` blue, an integrated GPU green and a discrete GPU yellow, with the adapter's name as the driver reports it, less the driver's own tag, trademark marks and processor boilerplate (`AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)` reads `AMD Ryzen 9 9950X3D`). The log and the configuration keep the full name. Night lighting reads enabled or disabled, or warns when it is on but cannot find the X-Plane installation and so serves dark textures. X-World Pro shows which continents were detected, or that it is not detected or its support is off. Text is light grey, and dark grey for a feature that is off or absent.

  The three feature lines lead with an emoji: 🌐 for the engine, 🌙 for night lighting enabled and 🌑 when it is not, 🌍 for X-World Pro. Because a terminal without a colour emoji font draws empty boxes instead, `tui.symbols` (default `auto`) can replace them with check, cross and warning marks. `auto` checks the terminal type, the locale, whether the session is over SSH, whether a colour font covers the emoji (fontconfig on Linux), and how far one emoji moves the cursor, and uses plain marks when any check fails. The choice and its reason are logged at startup.

- **Encoder backend policy** ([#203](https://github.com/samsoir/xearthlayer/issues/203)): The DDS encoder backend is chosen by one policy instead of a config string plus a wizard heuristic. It honours an explicit `texture.compressor`, but when `gpu` is set on a machine whose only GPU is the one X-Plane renders with (every Apple Silicon Mac, any single-GPU PC) it logs a warning at startup and the dashboard's Status pane marks the Tile Processing Engine line with an amber `!`, because encoding then competes with the simulator. With no preference it chooses ISPC and never a GPU. The setup wizard's GPU step goes through the same policy, so it offers GPUs only when there are at least two. The policy reads the adapters the GPU path already enumerated, so it costs no second enumeration.

- **Prefetch capacity is a setting** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): `prefetch.capacity_share` sets how much of the machine the prefetch lane may use, as a fraction of the capacity that X-Plane's own tile requests get. The default is 0.35 and the accepted range is 0.05 to 0.50, so prefetch can never match the share X-Plane's requests have. Prefetch used to be capped at 15% of a pool it shared with X-Plane. It now has pools of its own, so it no longer competes with X-Plane's requests, but it still competes with the simulator for CPU. The share sizes only that CPU-bound work; the prefetch lane always has a full set of 1,024 download connections, because waiting connections cost the simulator nothing and prewarm throughput depends on them. Lower the value if prefetch costs frame rate. It is written into the generated config and documented in `docs/configuration.md`.

- **The setup wizard asks which imagery provider to use** ([#258](https://github.com/samsoir/xearthlayer/issues/258)): The wizard had four steps and none of them covered the provider, so every fresh install silently got the `bing` default. It was arguably the most consequential choice in the configuration and the only one the wizard did not offer. A provider step now runs third, before the cache step, because which imagery you get is more fundamental than how much of it to keep. The five options that need no account are offered first, so a first-time user reaches a working configuration without signing up for anything. A key or token is requested only for Google Maps and Mapbox, entered without echoing to the terminal, and pressing Enter keeps a credential that is already configured, so re-running setup does not mean finding your API key again. The currently configured provider is preselected, so re-running setup cannot quietly move a working installation to a different one.

#### Installation layout and startup

- **Platform-native directory layout** ([#193](https://github.com/samsoir/xearthlayer/issues/193)): XEarthLayer no longer keeps everything in `~/.xearthlayer`. Configuration, caches, data and logs now go where the system expects them: the XDG base directories on Linux, honouring `$XDG_CONFIG_HOME` and its siblings, and `Library/Application Support`, `Caches` and `Logs` on macOS. Separating the roles means a cache cleaner can reclaim regenerable tiles without touching settings, and a backup of `~/.config` captures configuration without sweeping up hundreds of gigabytes. Every location remains overridable, and one resolver now answers where anything lives rather than twenty call sites each constructing their own answer.

  Upgrading needs no action. The migration runs on first start and **relocates only `config.ini`, copying rather than moving it**. Nothing else is moved: whether two directories share a filesystem is not reliably answerable, since `rename` fails across btrfs subvolumes, bind mounts and overlayfs layers inside what `df` calls one filesystem, and a migration that moved half a terabyte on some machines and not others would be worse than one that never moves anything. Instead, anything sitting at an old location with data in it has that path written into the migrated configuration, so accepting the proposed layout cannot break a working installation. Locations with a real choice are read back for confirmation, keeping them is always the default, and without a terminal the question is deferred rather than blocking. The old configuration file is kept and rewritten so an earlier version still works if you roll back, and `xearthlayer migrate` re-runs the review, with `--dry-run` and `status`. See [directory-layout.md](docs/directory-layout.md), which also covers what is safe to delete afterwards.

- **Preflight check framework** ([#265](https://github.com/samsoir/xearthlayer/issues/265)): Startup prerequisites are now declared in an ordered registry that runs before command dispatch, rather than accumulating as unnamed conditionals at the top of the `run` command. Placement was the point: `run` and the setup wizard each answered "does this installation exist" independently from the same state, so a check living in `run` alone left `xearthlayer setup` treating an existing user as new and offering to overwrite a working configuration. Checks never call one another. They read from and contribute to a bootstrap context holding the validated inputs XEarthLayer launches from, so a misordered registry names the value it lacked instead of panicking, and inspection is separated from action so the whole registry can also be run as a report.

  Two prerequisites that should have existed and did not are included. **macFUSE presence** on macOS, where a missing or unapproved kernel extension previously surfaced as an opaque mount failure that said nothing about the cause, and now points at the approval steps in `docs/macos.md`. And a **running instance guard**, which nothing provided before, so a second instance could mount the same paths and share a cache directory with the first; a lock whose owner is gone is cleared and the run proceeds, since refusing to start until a user deletes a file would turn any crash into an installation that looks broken. Introducing the framework itself changed no behaviour, verified by diffing five startup scenarios against a binary built from the base commit.

#### macOS

- **macOS (Apple Silicon) release tarball** ([#201](https://github.com/samsoir/xearthlayer/issues/201)): Releases now ship `xearthlayer-<tag>-arm64-macos.tar.gz` on both the stable and pre-release channels. CI gained a blocking `Verify (macOS)` job on `macos-15`, and a macOS packaging failure aborts release publication. `docs/macos.md` covers installing it. There is no Intel Mac build. Thanks to [@dlicudi](https://github.com/dlicudi) for driving this change.

- **Signed and notarized macOS binaries**: Every macOS release, pre-release or stable, is now signed with the project's Apple Developer ID Application certificate, hardened runtime on and timestamped, and notarized by Apple before it is packaged. A tarball downloaded in a browser runs as it is, with no quarantine to clear. A bare executable cannot carry a stapled ticket, so the first run of a fresh download needs a network connection for Gatekeeper to fetch it. The release workflow signs when the signing secrets are present and otherwise ships an unsigned tarball as before, so a fork still builds; `make sign-macos` does the same for a release built by hand. The certificate, the notary key and their renewal are documented in [macos-signing-runbook.md](docs/dev/macos-signing-runbook.md).

- **Installer packages for macOS**: Each release now carries `xearthlayer-v<version>-arm64-macos.pkg` and `xearthlayer-publish-v<version>-arm64-macos.pkg` beside the tarballs. Open one and the Installer puts the command in /usr/local/bin, already on your `PATH`. The packages are signed and notarized with the ticket stapled, so they install without a network connection and without the first run check a downloaded binary gets. The Installer shows the MIT license to accept, and the runtime's package explains before installing that macFUSE must also be installed and approved, and ends with the next steps: `xearthlayer setup`, or macFUSE first. Homebrew and the tarballs are unchanged. Removing a package is two commands, listed in [docs/macos.md](docs/macos.md).

- **Homebrew tap for macOS**: `brew install --cask xearthlayer/tap/xearthlayer` installs the stable release on Apple Silicon, and `xearthlayer@prerelease` follows the dev, alpha, beta and rc tags; the two conflict so a Mac is on one channel at a time. The casks depend on the `macfuse` cask and refuse an Intel Mac with a clear message. The release workflow renders the cask for each tag's channel with the published tarball's hash and pushes it to the tap, so the tap is never edited by hand, and the tap audits and test-installs every cask on its own CI. Homebrew applies its download quarantine to casks, which is why this follows the signing work above.

- **The package publisher on Homebrew**: `brew install --cask xearthlayer/tap/xearthlayer-publish` installs the publishing tool, and `xearthlayer-publish@prerelease` follows the dev, alpha, beta and rc tags. The release workflow renders and pushes them with the runtime's casks from the same signed and notarized tarballs. The publisher does not need macFUSE, so its casks do not depend on it, and they install alongside either XEarthLayer cask.

#### Publishing

- **Library generations in the publisher** ([#333](https://github.com/samsoir/xearthlayer/issues/333)): A publisher repository now holds each scenery world as a library generation in its own folder, `v1/`, `v2/` and so on, with its library index, region metadata, coverage map, package working folders and archives. A published library URL then never changes meaning: a rebuilt world goes into a new generation with its own URL, and clients reading the old one keep the world they can use. Every command works in the current generation, `library list`, `library new`, `library use` and `library import` manage them, and `--library <gen>` runs any command in another. The generation versions a library's contents; the index format is unchanged.

  A repository from before generations must be upgraded once with `xearthlayer-publish upgrade --root-as v1` (with `--dry-run` to preview), and every other command refuses it until then. The upgrade copies the root library into `v1/` and moves in the package and archive folders it lists, reporting any it does not. The root library files stay exactly as they were, for the clients that read them, and no command writes them again; the repository's settings, such as the archive part size, are kept. Never publish from an upgraded repository with an older `xearthlayer-publish`, which would still write the root.

- **In-place DSF compression in the publisher** ([#124](https://github.com/samsoir/xearthlayer/issues/124)): `publish add` now writes every DSF as a single-entry 7z container, the format X-Plane has read natively since version 10 and the one Laminar ships its own Global Scenery in. DSF files were 58% of the European ortho package and were stored uncompressed inside a gzip archive; compressed in place with Laminar's profile (LZMA, 16 MiB dictionary) they take about 44% of the space, cutting the installed package by roughly a third and the download by an eighth. Nothing changes for the client: the archive format is the same, FUSE serves the file as it is on disk, and X-Plane decompresses it. The `packages` and `publish` commands need no new tools; the encoder is pure Rust.

- **Specification version enforcement** ([#124](https://github.com/samsoir/xearthlayer/issues/124)): The library index and package metadata formats have carried a specification version since 1.0.0 that no client ever checked. Both parsers now refuse a MAJOR newer than the build understands with an instruction to upgrade, and accept any MINOR or PATCH. This changes nothing for any file published so far; it exists so that a future format change can be published without older clients misreading it.

- **`publish release` records package sizes** ([#287](https://github.com/samsoir/xearthlayer/issues/287)): the download and installed sizes of each package are written into `region_metadata.json` under `size.<type>`, so the website and the package list can show what a region costs on disk before a user installs it. Fields the publisher does not model are preserved on the write. A repository with no metadata file still releases, with a warning, and a size that measures as zero, such as a `dist/` directory reclaimed by hand after upload, is called out by name rather than written silently.

- **`xearthlayer-publish delete`** ([#287](https://github.com/samsoir/xearthlayer/issues/287)): removes a regional package's library index entry, working directory and built archives. Omitting `--type` removes both the ortho and overlay packages. `--dry-run` reports what would go and how much it frees without touching anything, and the command confirms before acting unless `--yes` is given. GitHub release assets are deliberately left alone, since they must outlive the index entry while users are still installing from them.

#### Development

- **Per-binary make targets**: `make install-<binary>`, `make uninstall-<binary>` and `make release-<binary>` for each binary the workspace builds, generated from one list in the Makefile so that the daemon and TUI can be added as one line each. `make install` and `make uninstall` still cover every binary.

- **`make verify-macos`**: Runs `make verify` plus the live macFUSE smoke tests that CI structurally cannot execute, because macFUSE is a kernel extension and hosted runners cannot load one. Required before promoting a release to stable.

- **`docs/dev/cicd.md`**: Reference for the build pipeline and merge strategy, covering the branch model, release job graph, platform support tiers, release channels, status checks, and version propagation.

### Changed

#### Package management and publishing

- **The package library is the rebuilt world, generation v2** ([#334](https://github.com/samsoir/xearthlayer/issues/334)): The default `packages.library_url` is now `https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt`, library generation v2, the rebuilt world with night lighting. The library at the old URL stays as it was, frozen, for releases before 0.5.0, which cannot use the new scenery. A configuration that still names the old URL, or the staging library the 0.5.0 alpha testers used, reads the v2 library straight away: the first start after upgrading from 0.4.x rewrites it in the new configuration file and says so, and otherwise the startup notice and `xearthlayer config upgrade` do. The configuration kept for a rollback to 0.4.x keeps the old URL. A library URL of your own is never changed.

- **Package archives are built and extracted in process, with SIMD-accelerated compression** ([#274](https://github.com/samsoir/xearthlayer/issues/274)): Installing a package no longer runs the system `tar`, which in turn ran `gzip`. Archives are unpacked inside XEarthLayer by the `tar` crate over flate2, so the client needs no external tools to install a package, a step towards Windows support. Decompression uses flate2's `zlib-rs` backend, which selects AVX2, SSE or NEON instructions at run time, so the single packaged binary is fast on every CPU rather than tuned to the build machine. Extracting a fifth of the `af-north` ortho package (45,317 files, 1.5 GB) on a Ryzen 9 9950X3D took 1.05 s with system `tar` and 0.64 s in process, 1.64 times faster. Most of that comes from dropping the subprocess pipeline: the default pure-Rust backend managed 0.69 s, and the accelerated backend adds about 7% on top. The gain from faster inflate is modest because DSF files are already 7z compressed inside the archive, so gzip has little left to undo. An archive entry that would extract outside the package's directory still fails the install, as it did with system `tar`; the `tar` crate on its own would have skipped it silently.

  The publisher no longer runs `tar` and `split` either, so publishing has no external tool requirements and the startup probe for those tools is gone. The archive streams through the compressor straight into its parts, each hashed as it is written: the package is read once, and the full archive is never written out only to be read back for splitting and again for checksums. Parts keep the names and boundaries `split -b` gave them, checked byte for byte against the real tool, and archives still extract with system `tar`, so older clients are unaffected. Entries are written in sorted order with no timestamp in the gzip header, so rebuilding the same tree gives the same parts and checksums. Building the same `af-north` sample into 500 MB parts took 18.0 s with `tar`, `split` and a hashing pass, and 15.1 s in process; compression itself dominates and is single threaded in both.

- **Publishing is its own program** ([#284](https://github.com/samsoir/xearthlayer/issues/284)): `xearthlayer publish` is now `xearthlayer-publish`, a separate binary with the same thirteen subcommands, shipped as its own package. Every `xearthlayer publish <command>` becomes `xearthlayer-publish <command>`; nothing else changed, not the arguments, the repository layout, or the package format, and a package built by the new binary is byte for byte the one the old command produced. Publishing and streaming were always separate domains joined only by the package format, yet they shared one binary, so the runtime carried a map renderer, a second TLS stack and a 7z encoder it never used, and building a package meant installing a flight simulator service and passing its startup checks. The format itself now lives in a shared `xearthlayer-package` crate that both programs compile against, which is what keeps them from drifting apart.

#### Texture encoding

- **wgpu 30 and block_compression 0.10** for the GPU encoder (from 28 and 0.8). wgpu 29 replaced its Metal backend's `metal` and `block` crates with the maintained `objc2` family; `block` 0.1.6, last published in 2016, carried a `static` of an uninhabited type that every macOS build flagged with `the following packages contain code that will be rejected by a future version of Rust`. That warning is gone, and the two crates leave the dependency tree. Three call sites changed shape with no change in behaviour: `get_mapped_range` now returns a `Result`, which the two readback paths report as a compression failure instead of a panic, and the headless adapter probe says explicitly that it has no display handle.

### Fixed

#### Running XEarthLayer

- **`xearthlayer run` no longer sits silent before its dashboard opens** ([#325](https://github.com/samsoir/xearthlayer/issues/325)): Before the dashboard started, `run` worked out the size of every installed package by visiting every file in it, and then never used the sizes. With the whole world installed that is 5.3 million files: about 5 seconds with a warm disk cache and much longer after a reboot, with nothing on screen but whatever the startup checks last printed, so it looked like a hang. A package's size is now measured only when something shows it, such as `packages list` or the package manager, so `run` reaches its dashboard at once.

- **The X-World Pro order prompt can always be seen, and startup warnings are no longer lost** ([#326](https://github.com/samsoir/xearthlayer/issues/326)): When `scenery_packs.ini` loads XEarthLayer above X-World Pro, `run` asks whether to stop or continue. The question was printed to standard output and the menu to standard error, and whether to ask was decided from standard input alone, so with output redirected the menu could appear without its explanation, or not at all while XEarthLayer silently continued. The prompt is now drawn in one place, and only when it can be both seen and answered: it shows the file, the two lines, how to fix the order, and the two keys, `s` to stop and `c` to continue. A continue is remembered until `scenery_packs.ini` changes. Without a terminal, XEarthLayer continues with a warning and remembers nothing. Every startup warning, such as the configuration upgrade notice, now also goes to the log, and the dashboard's Status pane shows how many there were, because the dashboard replaces the screen they were printed on.

- **Only `xearthlayer run` writes `xearthlayer.log`** ([#320](https://github.com/samsoir/xearthlayer/issues/320)): Every command opened the log and emptied it as it started, so opening the package manager, or running any `packages`, `config` or `diagnostics` command, while a flight was in progress erased that flight's log, and the two processes then wrote to the same file. Now `run` is the only command that writes `xearthlayer.log`. The package manager and the `packages` commands write their own log, `xearthlayer-packages.log` beside it in the state directory (`~/.local/state/xearthlayer/` on Linux, `~/Library/Logs/XEarthLayer/` on macOS), appended to with a "Session started" line per command so a failed install's diagnostics survive the next command. Every other command writes no log file: its output is the terminal.

- **Command help describes 0.5.0**: Several `--help` pages still described earlier releases. `xearthlayer init` said it writes `~/.xearthlayer/config.ini`, and now names the platform's configuration directory and points to `xearthlayer config path`. `--debug` and `--profile` said they apply to every command, but only `run` and the `packages` commands write a log, so the help now says the others ignore them, and that a profile trace is written beside the log rather than into `logs/`. `run` said it mounts each package as its own filesystem, where it mounts one, `zzXEL_ortho`. `--temp-dir` said it defaults to the system temp directory, where it defaults to the `tmp` folder in XEarthLayer's cache directory. `--timeout` now says it is the per-chunk download timeout. The region code example for `AS-RUSSIA` named a package that does not exist. In `xearthlayer-publish`, `coverage --dark` no longer names CartoDB tiles, which #289 replaced with a locally drawn map, and the `--region` examples use current region codes.

- **`xearthlayer run` shuts down cleanly on SIGTERM and SIGHUP** ([#314](https://github.com/samsoir/xearthlayer/issues/314)): Only Ctrl+C was handled. A system shutdown, `kill`, a service manager stopping XEarthLayer, or closing its terminal killed the process outright, leaving the FUSE mount in place for X-Plane to read from and the caches unflushed. All three signals now unmount and shut down as Ctrl+C does, and the exit status names the signal, as a shell does: 130 for SIGINT, 143 for SIGTERM, 129 for SIGHUP. Quitting with `q` still exits 0. After SIGHUP nothing more is written to the terminal, which is gone: stdout and stderr are pointed at `/dev/null`, because a write to a dead terminal fails and a `println!` on that failure, including one inside the terminal library's own clean-up, would turn the clean exit into a panic. A dashboard error on that dead terminal no longer skips the unmount. The package manager gains the same protection: the terminal library's default input source never returned once the terminal was hung up, so a closed terminal left either screen spinning on one core with its work still in flight. Running under systemd, add `SuccessExitStatus=143` so a `systemctl stop` is recorded as a clean exit; see [running-service.md](docs/running-service.md).

#### Tile streaming and prefetch

- **The scenery index rebuilds in seconds, not minutes** ([#327](https://github.com/samsoir/xearthlayer/issues/327)): After any package was installed, updated or removed, `xearthlayer run` rebuilt the scenery index, which prefetch plans its work from, by reading every terrain file of every installed package. With the whole world installed that is nearly five million files: over four minutes even with the disk cache warm, and longer after a reboot, before the dashboard could start serving. Everything the index needs is in each terrain file's name, so it is now built from the folder listings alone, and a whole-world rebuild takes about 17 seconds. The position it computes for each tile was checked against every terrain file of an installed world and puts every tile in the same 1° region as before. A terrain file whose name is not in Ortho4XP's form is still read as before.

- **X-Plane no longer waits behind prefetch work** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): Prefetch and X-Plane's tile requests shared a request channel, a coalescer, the job queue, the worker pools and the download connections. At a boundary crossing or a turn prefetch legitimately queues thousands of tiles, and a request from X-Plane that arrived behind them waited until the generation timeout, which stalled the simulator and, through the timeouts, drove the VRAM growth reported in #296. Prefetch now runs in its own lane with its own pools, so its backlog cannot sit in front of an X-Plane request. While X-Plane is waiting on a tile to be generated, the prefetch lane admits no new work, and work it had already started finishes. Tiles that X-Plane generated during a pause are skipped when their prefetch job is admitted instead of being downloaded and encoded again. Cache hits never pause prefetch. The cost is a bounded rise in peak concurrency, because the lane is sized on top of X-Plane's capacity.

- **Prefetch now yields when X-Plane is reading heavily** ([#246](https://github.com/samsoir/xearthlayer/issues/246)): During a boundary crossing X-Plane opens many textures at once while XEarthLayer is downloading, encoding and writing, and prefetch kept submitting at full rate straight into that collision. It is the busiest moment of a flight, and it is what sets the memory floor: the system allocator grows to cover the worst burst it ever sees and does not give the space back, so one collision raises memory use for the rest of the session. Neither existing signal saw it. Resource pool utilisation measures our own pipeline, and most of a boundary load is served from cache so it never becomes pipeline work; the sim state flag reports X-Plane's own scenery loader rather than demand on the mount, and was never set during the flight that showed the problem. Prefetch now also watches how much memory is pinned by textures X-Plane currently has open, and reduces or defers a cycle when that is high, taking whichever pressure is greater. Deferred tiles are kept and retried rather than dropped, and cruise prefetch is unaffected. A deferral records both figures and which one caused it.

- **Tile generation capacity leaked away over a session** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): Each tile generation job holds one of a fixed number of slots while it runs, and gives it back when it completes. A job that ended early never completed: one killed by an X-Plane request timing out, one stopped, or one that failed outright. Each of those kept its slot for the rest of the session, so every timeout shrank the pool a little further. A smaller pool means more queueing, more queueing means more timeouts, and each timeout leaked another slot. A job that ends early now completes as soon as nothing of it is still running, and gives its slot back.

- **Prefetch kept re-planning scenery it had already queued** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): Prefetch records each 1°×1° region it has queued, so the next cycle moves on to the regions ahead. It only recorded a region when every one of its tiles had been accepted in a single submission. Submission stops when the request queue is full and finishes the rest over the following cycles, and a strip of scenery at cruise is larger than the queue, so most regions were split and never recorded. Nor was any region in which even one tile was already cached, since a cached tile is never submitted. Unrecorded regions were planned again as new, and every tile still waiting to be generated was submitted again. The duplicates did no extra work, but they kept the request queue full, where X-Plane's own requests compete with them for space, and inflated the logged batch sizes. A region is now recorded once each of its tiles has been accepted or found cached, however many cycles that takes.

- **Prefetch lost tiles when its executor was busy** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): A prefetch tile passed through two queues on its way to being generated. When the second was full the job was dropped, but the prefetch planner had already counted the tile as submitted, so it was never asked for again. On one stressed flight this happened 2,871 times, and many of those tiles later had to be generated while X-Plane waited. Prefetch now waits for room instead of dropping the job, so a busy executor slows prefetch down and the tile stays in the planner's backlog until it can be submitted.

- **Killed tile jobs stop downloading at once** ([#300](https://github.com/samsoir/xearthlayer/issues/300)): When a tile job was killed, for example by the FUSE generation timeout, its 256 chunk downloads kept running until the last one completed or timed out, holding their network and HTTP permits the whole time. On a stressed test flight with a 15 s timeout, killed jobs ended after a median of 20.8 s and competed with fresh work in exactly the minutes when requests were already timing out. The download task now hands the job's cancellation token to its chunk downloads: when the job is killed, every download still in flight is aborted and its permits returned before the task reports cancelled. Chunks that had already arrived keep their cache writes, so a retry of the same tile reuses them.

- **HTTP 404 chunk failures are no longer retried** ([#301](https://github.com/samsoir/xearthlayer/issues/301)): Every HTTP error was treated as transient and retried, whatever the status code. A 404 means the provider has no imagery at that position and zoom, for every provider XEarthLayer ships, so each retry spent a permit and a backoff delay with no chance of success. On the same test flight, 2,530 of 3,067 final chunk failures were 404s, almost all inside three minutes. A status response now carries its code, a 404 fails the chunk on the first attempt, and every other status (5xx, 429, token expiry) is retried as before. The Apple provider's token refresh now matches on the status itself rather than searching the message text, which could also match digits in a tile URL.

- **The per-chunk download timeout and retry count are now actually applied** ([#249](https://github.com/samsoir/xearthlayer/issues/249)): `executor.request_timeout_secs` and `executor.max_retries` were parsed, validated and reported by `config list`, and reached nothing. Both were copied into a settings struct whose only accessor had no caller, so the executor always used its compiled defaults. The timeout was worse than merely inert: [#160](https://github.com/samsoir/xearthlayer/issues/160) removed `download.timeout` and directed users to `executor.request_timeout_secs`, but the value the code read was still the old one, which by then no key could set. The effective per-chunk timeout was therefore a constant that no configuration could change. This matters on a slow or lossy connection, because a tile with any failed chunk is served to X-Plane but never cached ([#180](https://github.com/samsoir/xearthlayer/issues/180)), so the same tiles were regenerated on every flight with no setting available to fix it. `--timeout` now overrides the key, having been inert for the same reason. Anyone who has not set these keys sees no change: the unset path resolves to the same values as before. Reported by [@mmaechtel](https://github.com/mmaechtel).

- **Back pressure is no longer reported as an executor shutdown** ([#272](https://github.com/samsoir/xearthlayer/issues/272)): When the executor's queue filled, each rejected tile logged `Failed to submit job - executor may be shutdown` at warning level. A full queue and a departed executor were indistinguishable to the caller, and on a slow system the full queue is overwhelmingly the common case: one reported session produced roughly 200 of these lines in a single burst from a healthy executor that went on serving tiles for another 19 minutes. The log's loudest signal told the operator their executor had died when it was shedding prefetch work exactly as intended. The two cases are now distinguished at the point of submission. Shed work is recorded at debug level and described as shedding, a genuinely gone executor keeps the warning, and the garbage collector likewise treats a full queue as a reason to wait rather than a failure to report.

- **The dashboard shows prefetch state, lane capacity and FUSE latency** ([#296](https://github.com/samsoir/xearthlayer/issues/296)): The prefetch section reported a mode and two counters that never moved. It now shows one state (Disabled, Paused (demand), Holding (takeoff), Deferred (load), Ramping, Active or Idle) and a meter of how much of the prefetch lane's capacity is in use, with the number of jobs queued. The Scenery System section, beside the tile request figures, shows the median, 95th percentile and maximum time X-Plane waited for tile generation over the whole session, the share of requests served from cache, and the timeout total. The colour follows the latest minute that had any generation: amber at half the generation timeout, red past it. The same latency, the timeout count and the time prefetch spent paused are in each `Prefetch sample` log line, so a flight with prefetch on can be compared against one with it off.

- **GPU enumeration no longer opens an X11 connection** ([#255](https://github.com/samsoir/xearthlayer/issues/255)): Adapter enumeration probed every wgpu backend including OpenGL, and initialising OpenGL on Linux opens the X display. On a host where `DISPLAY` is set but no valid cookie is reachable, such as a long-lived tmux session over SSH, libX11 wrote `Authorization required, but no authorization protocol specified` directly to the terminal, bypassing the logger and corrupting the dashboard mid-render. The same line could land in the middle of a `diagnostics` dump, which is the output the bug report template asks users to paste. Enumeration is now limited to the backends XEarthLayer actually encodes on: Vulkan, Metal and DX12. On the reference machine the only adapter this removes is an OpenGL entry for a GPU already listed via Vulkan, so no hardware becomes unavailable. A host whose only adapter is OpenGL now uses the `ispc` compressor instead, which it would have needed regardless, since GPU encoding requires compute shaders.

#### Package management

- **Package sizes are recorded instead of measured on every listing** ([#324](https://github.com/samsoir/xearthlayer/issues/324)): `packages list`, `packages info` and every package manager refresh worked out each installed package's size by visiting every file in it. With the whole world installed that is 5.3 million files on each refresh: about 5 seconds with a warm disk cache, and longer after a reboot. The installer now records a package's size when it installs it, from the bytes it extracted, in a small file in the packages folder, `.xearthlayer-package-sizes`, and listings read that instead. A package installed before this change is measured once, the first time its size is shown, and recorded then. A recorded size is used only while the package's metadata file is the one it was recorded against, so a package replaced by other means is measured again. The record sits beside the packages rather than inside one, so it never makes the scenery indexes think a package changed.

- **Package commands detect a running `xearthlayer run`**: `packages remove` and `update` were meant to refuse while a package was mounted, but the check asked whether each package folder was itself a mount point, and since consolidated mounting `run` mounts one filesystem over `Custom Scenery/zzXEL_ortho`, so it never fired. The commands now read the instance lock `run` holds: while that process is alive, `update` and `remove` refuse the whole batch, and `install` refuses packages that are already installed (an update in disguise) while new packages install and are used from the next start. The refusal names the process and the instance lock: "XEarthLayer is running (pid N): stop it before updating or removing packages, or delete <lock file> if XEarthLayer is not running", because the lock outlives a `run` that exits and its process ID can be reused. `packages list --verbose` and `info` no longer print a mount line, which always read "Not mounted".

- **Installing a package could run out of disk space after passing the pre-flight check** ([#260](https://github.com/samsoir/xearthlayer/issues/260)): The check required twice the download size, on the reasoning that scenery archives barely compress because BCn texture data does not. The payload does not, but a package is millions of small files and gzip compresses the redundancy in tar headers, padding and the text files alongside the textures. Measured across every published region, extraction expands the download by 1.49x to 2.12x. Worse, the downloaded parts were kept on disk through reassembly and extraction, so the archive existed twice over alongside the extracted tree, putting the real peak between 3.49x and 4.12x. Installing North America passed a check for 151 GB and then needed 263 GB. Packages now extract straight from their verified parts with no joined archive (see **Package downloads no longer wait for installs**), and the estimate is raised to cover the measured worst case.

- **Archive file names in package metadata are validated before they become paths**: a package's metadata names its archive and each archive part, and the installer joined those names onto its temp directory unchecked. A name such as `../../x` wrote a downloaded part outside that directory, and an absolute name replaced the directory altogether; the checksums come from the same metadata file, so they could not catch it. This is the same class of flaw #287 closed for region codes, reached through the same untrusted input. Every file name is now required to be a single plain path component, and a package that breaks the rule is refused before anything downloads.

- **Region codes are validated before they become paths** ([#287](https://github.com/samsoir/xearthlayer/issues/287)): a package's region code is joined directly into a filesystem path, and `package_mountpoint` prefixes only the first path component it produces, so a `..` segment further along survived untouched. A code such as `x/../../../../tmp/evil` therefore resolved outside the directory it was joined to.

  On the runtime side that directory is the user's Custom Scenery folder, and the code arrives as the title of package metadata fetched over HTTP, so a hostile or compromised package library could direct an install to write outside the scenery folder. On the publisher side it is the package repository, where the same code reaches a recursive delete.

  A region code is now rejected if it is empty, contains a path separator, or is a bare `.` or `..`, checked at every point untrusted input enters: both format parsers, the installer, and the publisher's archive, release and delete paths. A dot pair inside a name, such as `foo..bar`, has no traversal power and is still accepted, as are multi word titles. No package published so far is affected; every existing region code is a plain identifier.

#### macOS

- **Finder shows the ortho mount as `zzXEL_ortho` on macOS** ([#305](https://github.com/samsoir/xearthlayer/issues/305)): Finder shows a mounted volume's name in place of the folder it is mounted on, and XEarthLayer never named its macFUSE volume, so Custom Scenery showed the mount as macFUSE's default, `macFUSE Volume 0 (xearthlayer)`. The folder itself was always `zzXEL_ortho`, which is what X-Plane and the terminal see, so scenery loaded correctly; only Finder was misleading. The volume is now named after its mount point. Linux has no volume names and is unchanged.

- **A Finder window open during an install no longer hides the package on macOS** ([#303](https://github.com/samsoir/xearthlayer/issues/303)): An install unpacks a package into a temporary `extracted/` folder and moves the single package folder it finds there to the install location. Finder writes a `.DS_Store` into any folder it displays, so with a Finder window on the temp directory, the installer found two entries instead of one and moved both into a new folder, leaving the package nested one level deep inside a folder of its own name. The install reported success, but `run`, `packages list` and `packages check` could not see the package. The installer now recognises the package folder by its name, whatever else sits beside it. A package already installed this way can be repaired without downloading it again by moving the inner folder up one level; the issue has a script.

- **No linker warnings on macOS builds**: Every macOS build printed `ld: no platform load command found in ... kernel_ispc.o, assuming: macOS` twice, once per prebuilt ISPC kernel in the `intel_tex_2` texture encoder. The kernels were compiled by an ISPC that predates the load command Xcode's linker has required since 15.1. The dependency now comes from a fork of its 0.5.0 release in which each Darwin kernel object is re-linked to carry the load command, with its machine code and exported symbols unchanged; the fix is offered upstream. Nothing changes on Linux.

#### Publishing

- **`publish scan` failed on an Ortho4XP tiles root** ([#286](https://github.com/samsoir/xearthlayer/issues/286)): the zoom overlap pass expected a package directory and looked for `terrain/` directly beneath the source, so every ortho scan of the documented input printed its results and then exited 1. Overlaps are now aggregated across the tile directories beneath the root, and a failure in that pass is reported as a warning rather than failing the scan.

- **Coverage maps silently rendered a watermark** ([#289](https://github.com/samsoir/xearthlayer/issues/289)): CartoDB began requiring an API key and answered requests with HTTP 200 and a small PNG reading "API KEY REQUIRED" rather than an error, so `publish coverage --dark` exited zero, wrote a structurally valid image, and produced an unusable map. Every check short of looking at the picture passed.

  Region fills are also opaque now, and a region that supersedes another is drawn over it. Translucent fills blended a region with the one it replaces into a third colour, so neither could be read: on a map showing both the legacy `NA` package and its replacement, the whole of North America appeared as one shape. Genuine overlaps between unrelated regions are rare, and where they exist the newer scenery wins, which is what a user installing everything would actually get. Draw order follows the `supersedes` field in `region_metadata.json`, so adding a region needs no code change.

  The basemap is now drawn locally from Natural Earth coastline data vendored in the publisher, rather than fetched as raster tiles. A coverage map needs a land silhouette and the regions drawn over it, and buying the silhouette from a third party cost an API key, a network round trip per tile, and a failure that reported success. Rendering it here makes the output deterministic, byte identical between runs, and produced without any network access at all, which also removes the `staticmap` dependency and its HTTP stack. Both the light and dark themes are rendered this way; leaving either on tiles would have preserved the failure mode.

#### Development

- **`make bump-version` was broken on macOS and covered only two files**: it used GNU-only `sed -i`, and updated only `Cargo.toml` and `pkg/rpm/xearthlayer.spec`. It now uses a portable in-place rewrite and updates all five version-carrying files. `Cargo.toml`, `Cargo.lock` and `version.json` get the full semver, while `pkg/rpm/xearthlayer.spec` and `pkg/arch/PKGBUILD` get the hyphen-stripped base version, since RPM and Arch version fields cannot contain a hyphen. That missing coverage is why the RPM spec had drifted to `0.2.5` and the PKGBUILD to `0.2.0`; both are now correct.

### Removed

#### Tile streaming and prefetch

- **Automatic prefetch mode selection, which never ran** ([#277](https://github.com/samsoir/xearthlayer/issues/277)): The documentation described prefetch measuring tile throughput during the initial scenery load and choosing aggressive, opportunistic or disabled from it. That calibrator was built and unit tested but never connected: nothing fed it samples and nothing read its result, so the default `mode = auto` has always run opportunistic, on every platform. It is removed rather than wired, because every prefetch change since was flight tested and tuned against opportunistic, and enabling selection now would change that behaviour on a signal that has never been exercised in the field. **Prefetch behaves exactly as before**; only the description changes. `prefetch.mode` itself is gone too, see **`prefetch.mode`** below. `xearthlayer config upgrade` removes `prefetch.calibration_aggressive_threshold`, `prefetch.calibration_opportunistic_threshold` and `prefetch.calibration_sample_duration`, which configured the calibrator. `config upgrade` can now rewrite a retired value as well as remove a retired key, and the startup warning counts both.

- **FUSE position inference and the scene tracker** ([#204](https://github.com/samsoir/xearthlayer/issues/204)): `InferenceAdapter`, the `SceneInference` position source and the `scene_tracker` module are gone. The adapter was never constructed, and the scene tracker processed an event for every DDS texture X-Plane opened, for no reader. On macOS, generated textures are served through the kernel page cache because direct I/O crashes X-Plane's memory-mapped texture loader under macFUSE, so FUSE sees only each texture's first read and the dashboard's FUSE read counters under-report there. That is now the documented and only consequence: aircraft position comes from the X-Plane Web API on every platform. The prefetch status's own GPS status and aircraft snapshot went too: the runner wrote them on every telemetry transition and nothing read them, since the dashboard takes telemetry status from the aircraft position module.

#### Commands and configuration

- **`prefetch.mode`** ([#340](https://github.com/samsoir/xearthlayer/issues/340)): Prefetch is switched on and off by `prefetch.enabled` alone, which stays `true` by default, or for one run by `xearthlayer run --no-prefetch`. Of the mode's values, `opportunistic` and `aggressive` had come to behave the same, and `disabled` switched prefetch off by a second route. **A configuration that switched prefetch off still has it off**: `mode = disabled` is read as `enabled = false` wherever the two lines are, an explicit `enabled = false` is never turned back on, and any other mode value, including `auto` and values earlier versions refused, is ignored. `xearthlayer config upgrade` writes `enabled = false` for `mode = disabled` before it removes the line, and names the change; the startup notice counts a leftover `mode` line as one deprecated setting. The copy of the configuration kept for a rollback to 0.4.x carries the same `enabled` value, which 0.4.x honours. `config upgrade` can now move a retired setting's value to the setting that replaces it, as well as remove a retired key or rewrite a retired value.

- **`xearthlayer publish`** ([#284](https://github.com/samsoir/xearthlayer/issues/284)): Replaced by the `xearthlayer-publish` binary, see Changed. There is no forwarding stub; the subcommand is gone in this release.

- **`xearthlayer cache migrate`** ([#268](https://github.com/samsoir/xearthlayer/issues/268)): The command that moved a flat disk cache into region subdirectories, deprecated since the region layout became the default in v0.3.1 and marked for removal in v0.4.0. Nothing changes in practice: the cache scan only descends into region directories, so files still sitting in a flat layout have been invisible to XEarthLayer since that release whether or not this command existed. If you have not run XEarthLayer since before v0.3.1, those files are stale and can be deleted, or cleared with `xearthlayer cache clear`. The cache refills on demand.

- **Configuration keys that configured nothing** ([#249](https://github.com/samsoir/xearthlayer/issues/249)): `executor.max_concurrent_jobs` and `executor.retry_base_delay_ms` are removed, joining `network_concurrent`, `cpu_concurrent` and `disk_io_concurrent`. `max_concurrent_jobs` named no limit; it was only the number the dashboard divided by, while job admission is bounded by task dispatch and the resource pools, neither of which consulted it. `retry_base_delay_ms` could not be honoured at all, because the delay between chunk retries is a constant in the retry loop. Retry count stays configurable through `executor.max_retries`. `xearthlayer config upgrade` removes both, along with the deprecated `[control_plane]` and `[download]` sections. The `--parallel` flag on `run` is removed for the same reason: it set a concurrency value nothing read, and concurrency is deliberately derived from the host rather than configured.

## [0.4.8] - 2026-09-01

Installation fixes. Nothing in the running program changed. This release exists
because installing it was broken, for prebuilt packages and from source alike.

### Fixed

- **Prebuilt Linux packages would not install on Debian 12 or Ubuntu 22.04 LTS**: The `.deb` and the Linux tarball are both cut from a single build job, so both carried its glibc requirement. That job ran on GitHub's `ubuntu-latest` image, and when GitHub moved that label from Ubuntu 22.04 to 24.04 the requirement rose from glibc 2.34 to 2.39 with no commit on our side. Both artifacts stopped starting on any distribution older than Ubuntu 24.04, reported as a `libc6` version error. Exactly two symbols were responsible, `pidfd_spawnp` and `pidfd_getpid`, which the standard library's process spawn path references when compiled against a glibc that provides them. The release binary is now built inside a pinned `ubuntu:22.04` container rather than on a runner label we do not control, which restores the 2.34 floor and covers Ubuntu 22.04 LTS, Debian 12 and RHEL 9 onwards. A release now fails outright if the binary requires a higher glibc than declared, so the floor cannot rise again unnoticed.

- **Building from source failed with a formatting error instead of a version error**: On a toolchain older than the project supports, `make install` stopped at a `cargo fmt --check` diff about an unrelated function, which reads as though the source in the repository is malformed. The real cause is that several dependencies require a recent compiler, wgpu needing 1.92 and image needing 1.88, so the build could never have succeeded. `rust-toolchain.toml` already pinned the correct version, but only rustup reads that file, so a distribution-installed cargo ignored it silently. The workspace now declares `rust-version`, and cargo refuses up front with the version it requires and the version it found.

- **`make install` ran the full contributor check suite**: Installing from source depended on `make verify`, which runs rustfmt, clippy with warnings denied, and the entire test suite. A user building from a clean clone was therefore blocked from installing by a formatting nit in code they did not write. This also suppressed the fix above, because the formatting check runs first and does not enforce `rust-version`. `release` and `install` now build and install. The check suite is unchanged for the people it is for, and still runs in CI and through `make pre-commit`.

- **Build instructions referenced targets that do not exist**: The README and the getting started guide both documented `make release-gpu` and `make install-gpu`, which have never been targets. The premise was also wrong: GPU encoding requires no special build, since wgpu is an unconditional dependency and the compressor is selected at runtime with `texture.compressor`. Neither document mentioned that Rust is needed at all, and the README linked to no releases page, so every reader was funnelled into building from source whether or not they wanted to. Both now lead with prebuilt packages, state the glibc and Rust requirements, and document GPU encoding as the configuration setting it actually is.

## [0.4.7] - 2026-08-30

### Added

- **Committed-memory and allocator telemetry** ([#227](https://github.com/samsoir/xearthlayer/issues/227)): The `Memory sample` line gains `anon_mb` and four glibc accounting fields. `anon_mb + swap_mb` is the process's committed footprint, what the OOM killer scores, and should be quoted in place of `vm_mb`, which also counts address space that is mapped but never touched. Thread stacks measured 2.21 MB each against a pool cycling between 37 and 586 threads, so `vm_mb` carries a sawtooth of roughly a gigabyte that is not memory at all; two people reading this trace mistook that artifact for a finding before it was identified. `heap_mb`, `mmap_mb`, `inuse_mb` and `heap_free_mb` separate arena retention from genuine retention: `heap_free_mb` rising is the allocator holding free space, `inuse_mb` rising is the process holding objects, and all four flat while `anon_mb` climbs means the growth is outside malloc entirely. A `malloc_trim` line at shutdown reports how much of the footprint was releasable.

- **Periodic memory and prefetch telemetry** ([#209](https://github.com/samsoir/xearthlayer/issues/209)): A `Memory sample` line every 60 seconds reports RSS, virtual size, swap, thread count, tiles completed, chunk totals, per-tier cache sizes, and in-flight write counts. A companion `Prefetch sample` line reports the region-state distribution, promotion counts by path, divergence and demotion counters, and on-demand FUSE generations. Both emit at INFO, so a long flight produces a usable trace without running the whole session at `--debug`, which is impractical to read and is overwritten on the next launch. Added to diagnose a 12-hour flight that ended in an OOM kill at 64 GB against a configured 4 GB memory cache, with no application error and nothing in the log to distinguish the candidate causes.

- **Prefetch divergence detection** ([#176](https://github.com/samsoir/xearthlayer/issues/176)): When FUSE has to generate a tile on demand inside a region that prefetch has marked complete, the claim was wrong. XEarthLayer now detects that contradiction and clears the region's state so it is prefetched again, rate-limited to one demotion per region per 120 seconds so that ordinary cache eviction cannot cause churn on a long flight. Every divergence is counted even when the demotion is suppressed, so the two figures can be compared.

- **Scenery index completeness reporting** ([#176](https://github.com/samsoir/xearthlayer/issues/176)): `.ter` files that fail to parse are now counted and surfaced as one aggregated warning per package with sample paths, rather than being silently skipped. `xearthlayer scenery-index status` gains a completeness line showing indexed tiles against files found on disk.

### Fixed

- **Memory grew for as long as you flew, until the system killed the process** ([#227](https://github.com/samsoir/xearthlayer/issues/227)): A twelve-hour flight ended in an out-of-memory kill at 64 GB against a configured 4 GB cache, with no application error and nothing in the log to separate the candidate causes.

  **Nothing was leaking.** Bytes actually in use stayed flat at 572 to 725 MB across an eighteen-fold increase in work; everything was being freed. What grew was the C allocator's *retention* of freed memory, which is why nothing in the code ever looked wrong.

  glibc gives threads separate heap arenas to avoid lock contention, and returns memory to the operating system only by trimming the **top** of one. Space stranded below a still-live allocation stays committed for the life of the process, so an arena grows to cover the worst burst it ever saw and never gives that space back. The total is the sum of every arena's personal high-water mark. With a ceiling of eight arenas per core, each new burst could recruit *fresh* arenas that had never seen a peak. Rare traffic peaks were being converted into permanent floor, one arena at a time.

  Three mechanisms, fixed together. A generated texture is 11.17 MiB, and glibc's threshold for serving an allocation that size by `mmap`, which does return memory on free, adapts *upward* past that size after a single tile, after which every arena serving a tile keeps the space; the threshold is now pinned, at a measured 0.16 ms per tile. The thread pool carrying encoding and disk I/O accepted the runtime's 512-thread default and reached 581 threads, each excursion ratcheting the high-water mark; it is now sized from the work that actually queues on it. And the arena count itself is now capped, so once each arena has seen its worst burst there are no fresh ones left to recruit and the total converges.

  Measured across matched eleven-hour flights, before and after: committed memory **11,580 → 9,687 MB**, allocator arenas **6,091 → 4,038 MB**, swap **1,063 → 533 MB**, and growth steps after initial sizing **18 → 1**. Throughput was unchanged at 3.03 against 3.06 textures per second.

  Both allocator settings defer to an explicit `MALLOC_MMAP_THRESHOLD_`, `MALLOC_ARENA_MAX`, or `GLIBC_TUNABLES` entry, so anyone tuning the allocator themselves keeps control. All three fixes are specific to Linux's GNU C library; macOS uses a different allocator and is unaffected, and for now unprotected.

- **Serving a tile copied all of it to deliver 4%** ([#237](https://github.com/samsoir/xearthlayer/issues/237)): X-Plane reads about 4% of each generated texture, in two calls. Delivering it copied the whole 11.17 MiB, out of the memory cache, again through each of two request coalescers, again on the job result, and once more per reply, even when the bytes were already resident. The payload is now reference-counted from the cache to the kernel, so a read borrows the tile and slices it. Measured over an 11.5-hour flight, the read path obtained exactly the bytes it delivered at every one of 690 samples, against 25.6 times as many before.

- **Handle budget exhaustion was invisible** ([#236](https://github.com/samsoir/xearthlayer/issues/236)): Past its ceiling, the per-open tile cache silently stops memoising and every read resolves its tile again, the cost the previous release removed, reintroduced with no symptom but a rising counter that looks identical to the fix not working. Exhaustion is now counted on the `Memory sample` line and warned once at default log level, and the ceiling is logged at mount so a trace is self-describing.

- **Arch and CachyOS packages failed to build** ([#222](https://github.com/samsoir/xearthlayer/issues/222)): The release workflow re-authored the PKGBUILD from scratch rather than templating the one in the repository, and that copy omitted the flag disabling link-time optimisation. Arch enables LTO by default, which causes a dependency's C sources to compile without machine code, so linking failed with every symbol undefined. The duplicate is deleted, `.SRCINFO` is now derived rather than hand-written, and the release job builds the package with a stock configuration so a PKGBUILD that cannot build cannot ship. Reported by [@goon818](https://github.com/goon818).

- **Counters were documented as per-interval but were cumulative** ([#229](https://github.com/samsoir/xearthlayer/issues/229)): `AggregatedState::reset()` had no production caller, so every field it zeroed had always accumulated since process start, while the code, its tests and several comments read as though a reset ran, which produced at least one incorrect conclusion during earlier work. The function is removed rather than wired up: it also zeroed eight in-flight gauges maintained by increment/decrement pairs, so calling it would have stranded pending decrements and under-reported live work every interval. The documentation now states that counters are cumulative and that a rate comes from differencing successive samples.

- **Slow regions were permanently retired as having no scenery coverage** ([#226](https://github.com/samsoir/xearthlayer/issues/226)): Two observations that mean opposite things, "the scenery index attributes no tiles to this region" and "this region's tiles have not arrived yet", shared one retirement path, so a region that was merely slow was written off after three attempts and never retried. The state is now reachable only when the index genuinely attributes zero tiles. A region that stalls with tiles outstanding is instead *deferred* on a 20/30/40/60 second ladder, so its tiles stay retryable, and an on-demand request from the sim clears the deferral immediately. Reported by [@mmaechtel](https://github.com/mmaechtel).

- **Every FUSE read rebuilt the whole file or texture to answer it** ([#233](https://github.com/samsoir/xearthlayer/issues/233), [#234](https://github.com/samsoir/xearthlayer/issues/234)): The kernel caps each FUSE read at 1 MiB regardless of what the application asked for, so one texture or terrain file arrives as many ranged calls. Both read paths answered each by materialising the entire object and discarding all but the requested window, up to 238 times over for the largest installed ortho DSF, and for generated textures a full executor round trip per call, each copying the whole tile out of the memory cache twice. Passthrough files now read only the requested range, and a generated tile is produced once per file open and sliced thereafter. Measured across a four-minute scene load: 24 GiB of copying avoided.

- **An internal event queue grew without bound and was never read** ([#234](https://github.com/samsoir/xearthlayer/issues/234)): The FUSE layer sent a DDS access event on every texture read into a channel whose consumer was never connected, so the queue accumulated for the life of the session. The Scene Tracker already carries the same signal and is drained.

- **Prefetch region promotion ran a drifted duplicate** ([#176](https://github.com/samsoir/xearthlayer/issues/176)): Two implementations existed of the question "which tiles belong to this DSF region". One was corrected five months ago to filter by region and deduplicate; the promotion path called the other, uncorrected copy. In practice the fast promotion path demanded tiles belonging to neighbouring regions and so could effectively never fire, leaving a rescue path to promote whole regions on the evidence of a single arbitrary tile. `SceneryIndex::tiles_in_region` is now the single definition consumed by the submit, promote and rescue paths alike, and both paths share one full-coverage predicate that distinguishes "checked and absent" from "no authoritative source to consult",  the latter no longer counts toward permanently excluding a region. A region's tiles now also count as covered when they ship inside an installed scenery package, which prefetch deliberately never downloads; previously such regions could never be confirmed and were retired as having no coverage. Validated over a 6-hour flight: 238 promotions, all on the fast path, against a prior baseline of 4 fast-path promotions to 61 rescue-path.

- **Incomplete mipmap chains caused terrain banding at distance** ([#212](https://github.com/samsoir/xearthlayer/issues/212)): Generated DDS tiles declared a 5-level mipmap chain where a 4096×4096 texture supports 13. X-Plane clamps sampling at the last declared level, so beyond that distance the texture was undersampled rather than filtered, appearing as regular banding along terrain contours at grazing angles, independent of provider and zoom level. Complete chains are now emitted. Thanks to [@mmaechtel](https://github.com/mmaechtel) for the report and fix.

- **Disk write bytes attributed to the wrong cache tier** ([#216](https://github.com/samsoir/xearthlayer/issues/216)): `chunk_disk_bytes_written` accumulated bytes from both cache tiers despite its name. Chunk writes (~14 KB, thousands per second) and DDS tile writes (11.17 MB, a few per second) emitted the same untiered event, so roughly 79% of the chunk-named counter was in fact DDS bytes at measured flight rates. Writes are now attributed per tier, and the tier concept is represented once rather than in several parallel forms.

- **Coverage map colours diverged from the published legend** ([#200](https://github.com/samsoir/xearthlayer/issues/200)): `publish coverage` hardcoded its region colours instead of reading `region_metadata.json`, so a colour change in the metadata repainted the legend but not the map. Metadata is now authoritative, an unknown colour name is a hard error rather than a silent fallback, and the dark-mode variant is derived from the same source.

- **Config sizes with decimal values were rejected or misparsed** ([#218](https://github.com/samsoir/xearthlayer/issues/218)): `format_size` and `parse_size` were nominal inverses that did not round-trip, a written value such as `1.5 GB` could not be read back. The parser now accepts decimals, with guards against the saturating float-to-integer casts that a naive implementation introduces, and the memory recommendation rounds to whole gigabytes so the value it writes is one it can read.

- **CI could not cut a release after a toolchain advance** ([#207](https://github.com/samsoir/xearthlayer/pull/207)): Rust 1.97's clippy promoted two lints to hard errors under `-D warnings`, failing `make verify`, including the release workflow's own gate.

- **A damaged cache file stopped XEarthLayer from starting** ([#253](https://github.com/samsoir/xearthlayer/issues/253)): The index caches were read with no bound on how large a single field could claim to be, so one corrupt byte could be read as a length of several exabytes. The allocation failed and the process aborted mid-startup, with no error a user could act on and no remedy except deleting a file most people do not know exists. The intent to discard a bad cache and rebuild it was already in the code and could never run: an allocation failure aborts the process rather than returning an error the caller can catch. Every cache now bounds what it reads by the size of the file it is reading, writes durably so a partial file is never promoted, and deletes an entry it cannot trust so the next read regenerates it. This also repairs a second case with the same shape,  DDS tiles written by 0.4.6 are the wrong size for 0.4.7 and were served as magenta placeholders indefinitely because nothing removed them. They are now replaced on first use, so expect one slower flight after upgrading from 0.4.6 while the cache refills.

- **Regions were retired as uncovered on the strength of no evidence** ([#228](https://github.com/samsoir/xearthlayer/issues/228)): Prefetch marks a region as having no scenery so that it stops requesting tiles there. When no scenery index was loaded, the lookup returned "no tiles",  indistinguishable from an index that had been consulted and genuinely found none,  so regions were retired without anything having been checked. Anyone running without installed ortho packages had the entire world marked as uncovered. Not being able to tell is now distinguished from having looked and found nothing, and only the latter retires a region.

- **Three settings were reported by `config list` but never reached the runtime** ([#248](https://github.com/samsoir/xearthlayer/issues/248)): Each was parsed, validated and echoed back, while a hardcoded constant or a default silently won. `generation.timeout` now bounds a blocking FUSE read, which lowers the effective limit from 30 seconds to the documented default of 10 before a placeholder texture is returned. `cache.dds_disk_ratio` now sizes the DDS and chunk disk budgets, which had always split 60/40 regardless of the setting while the dashboard displayed the configured figure. `executor.max_concurrent_jobs` moved section in an earlier release without the parser following, so a configuration file XEarthLayer had written could not be read back. Reported by [@mmaechtel](https://github.com/mmaechtel).

- **`xearthlayer diagnostics` could hang indefinitely** ([#251](https://github.com/samsoir/xearthlayer/issues/251)): Measuring the cache directory walked the entire tree, which on a multi-terabyte cache did not finish. Since the bug report template asks for diagnostics output, this blocked filing a report at all. The measurement is now bounded at five seconds and reports the size as unmeasured if it does not complete, rather than the report never printing. Reported by [@mmaechtel](https://github.com/mmaechtel).

### Changed

- **Reduced per-tile log verbosity** ([#209](https://github.com/samsoir/xearthlayer/issues/209)): Per-chunk and per-tile success lines moved from INFO to DEBUG. A 12-hour flight previously produced a 3.4 GB log competing for the same disk as the cache, which buried exactly the periodic samples added to diagnose it.

- **Removed the unused `fuser` dependency** ([#208](https://github.com/samsoir/xearthlayer/pull/208)): The crate was consumed only by two `#[allow(dead_code)]` legacy modules superseded by the fuse3 implementation. Removed along with 887 lines of dead code and stale documentation references.

### Removed

- **`cache.disk_io_profile`** ([#227](https://github.com/samsoir/xearthlayer/issues/227)): The setting selected an HDD, SSD or NVMe I/O profile, and nothing consumed the result,  the disk I/O limit it was supposed to size had been a fixed value for some time. It is removed rather than wired up, because the pool it described is now derived alongside the others. Storage *detection* is unaffected and still appears in `xearthlayer diagnostics`. A configuration containing the key loads normally, and `xearthlayer config upgrade` removes it.

- **Three executor resource-pool settings that never had any effect** ([#249](https://github.com/samsoir/xearthlayer/issues/249)): `executor.network_concurrent`, `executor.cpu_concurrent` and `executor.disk_io_concurrent` were parsed, validated and reported by `config list`, but no value ever reached a resource pool, the pools have always been sized from the host's logical core count by a separate, flight-tuned policy. `config list` compounded this by printing numbers from a *second* formula that contradicted the live one: on a 32-thread machine it reported a CPU capacity of 16 while the executor ran 40. Because no value on disk could describe anything the software did, none can represent a considered choice, so the keys are removed rather than wired up. Wiring them would have been a regression: a configuration written before v0.3.1 still carries the concurrency figure that release removed to fix priority inversion, and pool sizing is load-bearing for the memory behaviour fixed in [#227](https://github.com/samsoir/xearthlayer/issues/227). Pool capacities are no longer configurable. A configuration still containing the keys loads normally, and `xearthlayer config upgrade` removes them.

- **Two unreachable FUSE filesystem implementations** ([#233](https://github.com/samsoir/xearthlayer/issues/233)): `Fuse3PassthroughFS` and `Fuse3UnionFS` were both superseded by the consolidated ortho mount and neither was reachable from the running application. Removing them also retired the logger dependency-injection seam they were the last consumers of; `XEarthLayerService::start()` and `ServiceBuilder` no longer take a logger argument, which affects embedders but changes nothing about what is written to the log.

## [0.4.6] - 2026-05-10

### Added

- **Setup wizard: expanded cache configuration step** ([#154](https://github.com/samsoir/xearthlayer/issues/154)): The wizard's cache step now prompts for cache directory, disk cache size (default 25% of free space, floored to 10 GB), DDS-to-chunks disk ratio (default 0.6), memory cache size (default RAM ÷ 12, clamped to 500 MB – RAM ÷ 4), and the I/O profile in one place. Replaces the previous separate "system config" step. The disk cache default now reflects actual free space rather than a fixed 40 GB recommendation that ignored the user's storage situation, and the memory cache default treats the cache as a request absorber rather than a working-set holder (the on-disk DDS cache holds the working set).

- **Setup wizard: GPU encoding step** ([#153](https://github.com/samsoir/xearthlayer/issues/153)): When two or more GPU adapters are detected, the wizard now offers to offload DDS encoding to a secondary GPU, with a warning against picking the GPU X-Plane renders on. Single-GPU systems silently keep ISPC (CPU). Adapter enumeration runs behind a spinner since it can take 10–30 seconds while drivers are probed. Selection round-trips to `texture.compressor` and `texture.gpu_device` config values that the encoder reselects at runtime — verified by a property test pairing the wizard's adapter→config-string mapping with the encoder's config-string→adapter mapping.

- **Runtime control to disable XEL overlays** ([#152](https://github.com/samsoir/xearthlayer/issues/152)): New `packages.disable_overlays` config setting suppresses the consolidated `yzXEL_overlay/` symlink folder in Custom Scenery on `xearthlayer run` startup, so X-Plane does not load XEL overlays for the session. Overlay packages remain downloaded and cached locally — flipping the flag back to `false` and restarting reinstates them with no re-download. Use when running third-party overlay scenery (SimHeaven, Prefab Objects) that conflicts with XEL overlays. Distinct from `auto_install_overlays`, which controls whether overlays are *downloaded* alongside ortho packages.

- **Structured tracing across the package install pipeline** ([#194](https://github.com/samsoir/xearthlayer/issues/194)): INFO events at every stage transition (metadata fetch, download phase, reassembly, extraction, completion) and DEBUG/WARN/ERROR around per-part download attempts, retries, and failures. Makes flight-test bug triage actionable from the log file alone instead of requiring the user to reproduce in real time.

### Changed

- **Setup wizard restructure** ([#153](https://github.com/samsoir/xearthlayer/issues/153), [#154](https://github.com/samsoir/xearthlayer/issues/154)): Wizard is now four steps: X-Plane Custom Scenery → Package Location → Cache Configuration (consolidated) → DDS Encoding. The previous Step 4 "System Configuration" is folded into the cache step since its budgets derive from the same hardware detection.

- **Sensitive credentials masked in `xearthlayer config list`** ([#162](https://github.com/samsoir/xearthlayer/issues/162)): `provider.google_api_key` and `provider.mapbox_access_token` now display as `xxxxxxxx` in `config list` output so the command is safe to paste into bug reports. `config get` and `config set` are intentionally unmasked since they are authoritative user actions. Diagnostics report redaction now shares the same `ConfigKey::is_sensitive` predicate, so adding a new sensitive key in one place automatically propagates to both surfaces.

- **GPU adapter enumeration consolidated into `system::gpu`** ([#198](https://github.com/samsoir/xearthlayer/pull/198)): The wizard, encoder, and diagnostics report now share a single wgpu enumeration and selection module. Removed three duplicate copies of the wgpu instance setup and the encoder's `select_adapter` helper. The new module exposes `enumerate()` (metadata records), `enumerate_raw()` (live `wgpu::Adapter` handles), and `find_adapter()` (config-string → adapter selection) — paired with `GpuAdapter::config_value()` (adapter → config string) and locked together by a round-trip test.

- **Consolidated multi-part download path on a single strategy** ([#187](https://github.com/samsoir/xearthlayer/issues/187)): Removed `SequentialStrategy` and the `DownloadStrategy` trait. Every install now flows through a single semaphore-bounded path; `packages.concurrent_downloads = 1` reduces it to one active download at a time while keeping the same retry, progress, and cancellation semantics. Users on `concurrent_downloads = 1` previously got a code path with no per-part retry and no detailed progress; they now get both.

- **Google provider tile session parsing now uses serde** ([#163](https://github.com/samsoir/xearthlayer/issues/163)): Replaced manual `split("\"session\":")` JSON parsing with `#[derive(Deserialize)]`. The new path correctly rejects non-string `session` fields and malformed JSON that the previous string-search parser would silently misinterpret.

- **EU2 region colour for coverage maps** ([#189](https://github.com/samsoir/xearthlayer/pull/189)): Publisher coverage maps now distinguish EU2 from neighbouring regions.

### Fixed

- **CLI logging now initialises for every subcommand** ([#194](https://github.com/samsoir/xearthlayer/issues/194)): `xearthlayer.log` was previously written only by the `run` subcommand. `packages install`, `packages update`, `diagnostics`, and other subcommands ran with no file-level logging, so failures during install left no diagnostic trail. Logging is now initialised at top-level `main()` before subcommand dispatch, so every command writes to the configured log file. Includes a related fix where `process::exit()` skipped `LoggingGuard::drop()` and lost buffered log data on error exit — `main()` now returns `ExitCode` so the guard flushes correctly.

- **Package install no longer hangs after part failures; first failure aborts the install** ([#187](https://github.com/samsoir/xearthlayer/issues/187)): When any part exhausts its retries, the orchestrator sets a shared abort flag and other workers exit at their next abort check (between attempts and during backoff). Workers are collected via an `mpsc` channel for first-failure-wins detection rather than a sequential join loop. The temp directory holding partial downloads is wrapped in an RAII guard that wipes it on every exit path (Err return, panic, or success), eliminating leaked partial files. The user-facing error now identifies the first part that hard-failed by filename, the underlying error message, and a count of any other parts that failed before the abort cascade finished. Replaces the previous "stuck, need Ctrl-C" outcome with a clean non-zero exit and an actionable error message.

- **Disk-space awareness for diagnostics and package installs** ([#188](https://github.com/samsoir/xearthlayer/issues/188)): Three related defects on immutable-OS and small-disk installs:
  - Diagnostics now reports cache directory and packages location with available bytes alongside used (where it actually matters), instead of only `df /` of the rootfs (which on Bazzite, Silverblue, Kinoite, SteamOS and other ostree-based atomic distros is intentionally sized to its content and reads `100%` as the steady state). The rootfs line is now annotated `— normal on atomic distro` when XEL detects an ostree-deployed root via `/run/ostree-booted`.
  - Diagnostics now reads `cache.directory` from config rather than checking a hardcoded `~/.cache/xearthlayer` (which never matched the default `~/.xearthlayer/cache`), so the "Cache directory: (not created)" line was wrong for default-config users with a populated cache.
  - Package installs (`xearthlayer packages install <region>`) now run a pre-flight disk-space check after sizing parts via HEAD requests but before any bytes hit the network. Insufficient space fails fast with `insufficient disk space at <path>: required X GB, available Y GB` instead of mid-stream I/O errors during the download.

## [0.4.5] - 2026-05-05

### Fixed

- **Tiles assembled from failed chunk downloads are no longer cached** ([#180](https://github.com/samsoir/xearthlayer/issues/180)): Network failures during tile generation produced magenta-filled DDS tiles that were structurally valid (correct size + DDS magic) and persisted indefinitely in the memory and DDS disk caches, surviving even X-Plane's "Reload Scenery". On reconnect, re-requests would short-circuit to the poisoned cache instead of re-fetching. Cache writes are now gated on `ChunkResults::is_complete()`: tiles with any failed chunks are still served to X-Plane (so the sim doesn't stall during outages) but never persisted to memory or DDS disk. The chunk-disk tier was already correct (only successful HTTP downloads were cached), so it now functions as a natural retry-resume buffer on re-request — only the chunks that previously failed get re-fetched. Users who saw magenta tiles persist across an outage on v0.4.4 or earlier should run `xearthlayer cache clear` to purge any poisoned tiles.

## [0.4.4] - 2026-04-16

### Changed

- **Unified ground/cruise prefetch under single PrefetchBox** ([#172](https://github.com/samsoir/xearthlayer/issues/172)): Replaced the ring-based `GroundStrategy` (746 lines) with symmetric `PrefetchBox` (bias 0.5). Ground and cruise phases now share the same code path — ground uses a fixed extent with symmetric bias, cruise uses speed-proportional extent with heading bias (0.8). Eliminated dead `scene_tracker.loaded_bounds()` wiring that was never called in production.

- **Debug map renders actual prefetch box (SSOT)** ([#172](https://github.com/samsoir/xearthlayer/issues/172)): The coordinator now computes bounds once per cycle and publishes them as `BoxBoundsSnapshot` via `SharedPrefetchStatus`. The debug map reads these verbatim — no recomputation, no drift between display and reality. Region colours are now GeoIndex-authoritative: regions stay yellow (InProgress) until every tile is verified on disk, then flip green (Prefetched). New orange (Mixed) state shows when FUSE has served tiles from a prefetched region.

- **Three-tier cache metrics in TUI** ([#166](https://github.com/samsoir/xearthlayer/issues/166)): Split the combined "Disk" cache display into separate DDS Disk and Chunks tiers with independent hit rates. The TUI now shows a 3-column layout (Memory, DDS Disk, Chunks) with per-tier progress bars and hit/miss counters. DDS disk hit rate (93%+ in flight tests) is no longer hidden by chunk-level event volume.

- **Default `executor.max_concurrent_jobs` tuned to `num_cpus / 2`** ([#172](https://github.com/samsoir/xearthlayer/issues/172)): Reduced from `ceil(num_cpus × 0.75)` to halve CPU pressure on X-Plane during heavy prefetch. Flight-tested as the best compromise between prefetch throughput and simulator frame rate.

### Fixed

- **Prefetch coverage degrades on long-haul flights** ([#172](https://github.com/samsoir/xearthlayer/issues/172)): Multiple interacting defects caused prefetched regions to enter permanent dead states on flights over ~2 hours. Regions were marked `InProgress` before submission results were known, the `cached_tiles` shadow set tracked only ~6% of actually-cached tiles, and DDS disk cache lookups used chunk coordinates instead of tile coordinates (silently returning `false` every time). Fixed by deferring `mark_in_progress` until after successful submission, replacing the shadow set with authoritative DDS disk cache queries, and correcting the coordinate mismatch. Verified against a 9-hour LOWW flight log.

- **TUI cache hit rates reflect X-Plane experience, not prefetch traffic** ([#171](https://github.com/samsoir/xearthlayer/issues/171)): The Memory and DDS Disk tiers in the cache widget now render FUSE-only hit rates and counts, so the percentages reflect how well the cache is serving X-Plane's actual requests. Previously, aggregate counters included prefetch and prewarm traffic — a long-haul flight with a 100%-full memory cache would show ~47% hit rate because prefetch misses dominated the denominator. Added `is_fuse` discriminator to `DdsDiskCacheHit`/`DdsDiskCacheMiss` events, paired FUSE-only counters in state and snapshot, and wired the executor daemon to tag events based on `RequestOrigin`. The Chunks tier continues to use aggregate (there's only one chunk-read path, so aggregate equals FUSE there). Also fixed a latent bug in `manager/mounts.rs` where `fuse_memory_cache_hit_rate` was never recalculated during multi-service aggregation.

- **TUI queue display order reversed** ([#165](https://github.com/samsoir/xearthlayer/issues/165)): Queue column now shows oldest (completing) jobs at the top with new jobs appended at the bottom, matching the natural reading order for a processing pipeline.

## [0.4.3] - 2026-04-07

### Changed

- **Memory cache size reporting moved to provider** ([#156](https://github.com/samsoir/xearthlayer/issues/156)): `MemoryCacheProvider` now self-reports its size to metrics internally after each write/delete/GC, replacing the push-based pattern where callers emitted size after each operation. Eliminates cache domain logic leaking into tasks and adapters.

- **Configuration audit and consolidation** ([#159](https://github.com/samsoir/xearthlayer/issues/159), [#160](https://github.com/samsoir/xearthlayer/issues/160)): Removed 15 unused or redundant config keys (`[pipeline]`, `[download]`, `[control_plane]` sections and executor internals). Wired previously ignored executor settings (`cpu_concurrent`, `max_concurrent_jobs`, `request_timeout_secs`, `max_retries`). Default CPU concurrency reduced to 50% of logical cores for X-Plane coexistence.

### Fixed

- **Prefetch InProgress dead state** ([#157](https://github.com/samsoir/xearthlayer/issues/157)): Regions marked `InProgress` by the prefetch boundary strategy could enter a permanent dead state — never promoted to `Prefetched` and never retried. Added three-layer protection: DDS disk cache verification (promotes regions with tiles on disk), retry with attempt counter (up to 3 attempts), and `NoCoverage` fallback for persistently failing regions.

- **DDS disk cache metrics not displayed in TUI** ([#156](https://github.com/samsoir/xearthlayer/issues/156)): DDS disk cache hits were not emitting `disk_cache_hit` or `fuse_tile_served` metric events, causing the TUI to show 0% disk hit rate despite the cache working correctly. Added metric emissions on the DDS disk → memory promotion path.

- **Memory cache size showing 0 bytes in TUI** ([#156](https://github.com/samsoir/xearthlayer/issues/156)): Memory cache size metric was only emitted from external callers, missing the DDS disk → memory promotion path. Provider self-reporting ensures the metric is always current.

- **Session summary not printed on shutdown** ([#156](https://github.com/samsoir/xearthlayer/issues/156)): The session summary at exit was gated on `jobs_completed > 0`, which skipped it when all tiles were served from cache. Gate removed.

## [0.4.2] - 2026-04-06

### Added

- **DDS disk cache tier** ([#132](https://github.com/samsoir/xearthlayer/issues/132)): Three-tier cache hierarchy (memory → DDS disk → chunk disk → network). Encoded DDS tiles persist to disk, avoiding re-encoding on memory eviction (~3.5ms NVMe read vs ~50-200ms re-encode). Configurable disk budget split via `cache.dds_disk_ratio` (default 60% DDS, 40% chunks).

- **Speed-proportional prefetch box** ([#125](https://github.com/samsoir/xearthlayer/issues/125)): Prefetch box extent scales linearly with ground speed — 3.5° at 40kt to 6.5° at 450kt+. Reduces over-fetching during approach by ~45%, cutting burst sizes that contributed to swap-in storms on memory-constrained systems.

- **Stale telemetry safe mode** ([#125](https://github.com/samsoir/xearthlayer/issues/125)): When X-Plane position telemetry goes stale (5s), prefetch pauses entirely. On resume, `on_ground` from SimState determines phase reset (Ground or Cruise) before normal cycling restarts.

- **Version update check** ([#128](https://github.com/samsoir/xearthlayer/issues/128)): Non-blocking startup check against remote `version.json` with 24h disk cache. TUI dashboard shows persistent footer when an update is available. Configurable via `general.update_check` (default: true).

### Changed

- **GPU encoding is now built-in** ([#139](https://github.com/samsoir/xearthlayer/issues/139)): The `gpu-encode` Cargo feature flag has been removed. GPU encoding via wgpu compute shaders is compiled unconditionally into every binary. Select it at runtime via `texture.compressor = gpu` in config — no special build flags required. CI/CD pipeline simplified to a single binary variant.

- **fuse3 updated to 0.9.0** ([#134](https://github.com/samsoir/xearthlayer/issues/134)): Upstream switched serialization from bincode to zerocopy. `ReplyInit` adapted to new `#[non_exhaustive]` constructor pattern. Contributed by [@mmaechtel](https://github.com/mmaechtel).

- **Removed `prefetch.strategy` config setting** ([#136](https://github.com/samsoir/xearthlayer/issues/136)): Only the adaptive strategy exists; setting was redundant. Added to deprecated keys for automatic removal via `config upgrade`.

### Fixed

- **Debug map**: DDS disk cache hits now recorded in tile activity tracker — boundary tile loads were previously invisible to the debug map ([#125](https://github.com/samsoir/xearthlayer/issues/125))
- **Debug map**: Prefetch box extent propagated in no-plan status updates — live speed-proportional box now renders correctly during steady cruise ([#125](https://github.com/samsoir/xearthlayer/issues/125))
- **Download progress**: Completed download bars now clear so progress scrolls correctly for large packages ([#129](https://github.com/samsoir/xearthlayer/issues/129))
- **CI**: Website sync now triggers on release branch merge instead of during release workflow ([#127](https://github.com/samsoir/xearthlayer/pull/127))

## [0.4.1] - 2026-03-29

### Added

- **DDS Encoder Memory Optimization** ([#117](https://github.com/samsoir/xearthlayer/issues/117), [#120](https://github.com/samsoir/xearthlayer/issues/120)): Streaming mipmap architecture reduces peak memory across both CPU and GPU encoding paths
  - `MipmapStream` iterator yields one mipmap level at a time, eliminating intermediate clones
  - `DdsEncoder::encode()` fused pipeline — compress and drop each level incrementally
  - Owned `RgbaImage` signatures propagated through full trait chain
  - `ImageCompressor` trait (renamed from `BlockCompressor`) for single-level backends
  - `MipmapCompressor` trait for full-pipeline GPU backend — source image moved (not cloned), one channel round-trip per tile instead of 5
  - GPU worker-side mipmap iteration with buffer reuse across levels
  - ISPC path: peak heap -29% (8.55 GB → 6.06 GB), peak RSS -21%
  - GPU path: peak heap -21% (7.06 GB → 5.61 GB), peak RSS -44%, memory leaked -71%
  - Profiling and flight testing by [@mmaechtel](https://github.com/mmaechtel)

- **Parallel Package Downloads** ([#115](https://github.com/samsoir/xearthlayer/issues/115)): Configurable concurrent part downloads with per-part progress UI
  - `packages.concurrent_downloads` config setting (1-10, default 5)
  - Sliding-window execution model replacing batch-based parallelism
  - Per-part progress bars via `indicatif::MultiProgress` (queued, downloading, done, failed, retrying)
  - `RetryDownloader` with exponential backoff (3 retries, 2s/4s/8s)
  - Animated spinner for indeterminate stages (reassembling, extracting, installing)

- **Memory Profiling Guide** — `docs/dev/memory-profiling.md` for heaptrack installation, profiling, and A/B comparison

### Changed

- **Documentation restructured** ([#123](https://github.com/samsoir/xearthlayer/pull/123)): Consolidated planning artifacts into proper design docs
  - New `docs/dev/gpu-encoding-design.md` (from 6 scattered files)
  - Enriched adaptive-prefetch, FUSE, and package manager design docs with spec content
  - Archived 19 completed plans, implemented specs, and superseded docs to `docs/dev/archive/`
  - Removed `docs/plans/`, `docs/dev/plans/`, `docs/dev/specs/` directories

### Fixed

- **Default temp directory** now uses `~/.xearthlayer/tmp` instead of system `/tmp` ([#118](https://github.com/samsoir/xearthlayer/issues/118)). On Linux distros where `/tmp` is a `tmpfs` (RAM-backed), downloading multi-GB scenery packages caused OOM errors — reported by [@r0adrunner](https://github.com/r0adrunner)
- **CI**: GitHub Actions upgraded to Node.js 24-compatible versions ([#107](https://github.com/samsoir/xearthlayer/issues/107))
- **Release workflow**: `version.json` now updated on release branch instead of post-release push ([#109](https://github.com/samsoir/xearthlayer/pull/109))

## [0.4.0] - 2026-03-21

> **Breaking**: Replaces XGPS2/ForeFlight UDP telemetry with X-Plane's built-in Web API. The `[online_network]` config section and `udp_port` setting are removed. X-Plane 12.1+ is required for position telemetry.

### Added

- **X-Plane Web API Telemetry** ([#79](https://github.com/samsoir/xearthlayer/issues/79)): Real-time position and sim state via X-Plane's built-in Web API
  - `WebApiAdapter` — REST dataref lookup + WebSocket subscription at 10Hz
  - `SimState` — direct sim state detection (paused, on_ground, scenery_loading, replay, sim_speed)
  - Automatic reconnection with configurable interval
  - `prefetch.web_api_port` config setting (default: 8086)

- **Sliding Prefetch Box** ([#86](https://github.com/samsoir/xearthlayer/issues/86), [#98](https://github.com/samsoir/xearthlayer/issues/98)): Heading-biased prefetch region that slides with the aircraft
  - `PrefetchBox` — 6.5° extent with proportional 80/20 heading bias
  - Replaces boundary-monitor edge detection approach
  - `box_extent` and `box_max_bias` config settings
  - Retention tracking integrated with PrefetchBox bounds

- **Debug Map** ([#97](https://github.com/samsoir/xearthlayer/issues/97)): Live browser-based map for prefetch observability (feature-gated behind `debug-map`)
  - Leaflet.js map showing aircraft, prefetch box, DSF regions, and DDS tiles
  - Colour-coded region states: green (prefetched), yellow (in progress), red (FUSE loaded), grey (no coverage), purple (patched)
  - Per-tile activity tracking — FUSE on-demand vs prefetch origin
  - Stats panel with sim state, position, and region counts
  - `make debug-build` / `make debug-run` targets

- **GPU Pipeline Overlap** ([#80](https://github.com/samsoir/xearthlayer/issues/80)): Pipelined GPU encoding for improved throughput
  - While GPU compresses tile A, CPU uploads tile B
  - Panic recovery via `catch_unwind`, `map_async` error propagation
  - `device.on_uncaptured_error()` for device loss logging

- **FOPEN_DIRECT_IO** ([#65](https://github.com/samsoir/xearthlayer/issues/65)): Return `FOPEN_DIRECT_IO` for virtual DDS files, bypassing kernel page cache for reduced memory pressure

### Changed

- **Prefetch box resized** from 4°×4° to 6.5°×6.5° to match X-Plane's observed ~6×6 DSF loading area ([#98](https://github.com/samsoir/xearthlayer/issues/98))
- **Proportional heading bias** replaces binary forward/behind margins — smooth interpolation from 50/50 (perpendicular) to 80/20 (aligned) ([#98](https://github.com/samsoir/xearthlayer/issues/98))
- **TUI queue display** now shows one row per DSF region with aggregate tile progress instead of individual tiles ([#104](https://github.com/samsoir/xearthlayer/issues/104))
- **XEarthLayerService** consolidated to single `start()` constructor — removed 4 unused legacy constructors and private `build()` method ([#91](https://github.com/samsoir/xearthlayer/issues/91))
- **mod.rs files** sanitized — implementations extracted to focused modules across 5 modules ([#95](https://github.com/samsoir/xearthlayer/issues/95))
- **CI**: GitHub Actions upgraded to v5 for Node.js 24 compatibility ([#78](https://github.com/samsoir/xearthlayer/pull/82))

### Fixed

- **Prefetch executor flooding** — enforce `max_tiles_per_cycle` cap on sliding box strategy, preventing executor saturation on first cruise tick ([#87](https://github.com/samsoir/xearthlayer/pull/87)) — thanks [@mmaechtel](https://github.com/mmaechtel)
- **FUSE shutdown hang** when GPU pipeline and FOPEN_DIRECT_IO are both enabled ([#90](https://github.com/samsoir/xearthlayer/issues/90))
- **Pre-commit hook** now fails on formatting issues instead of silently fixing them ([#101](https://github.com/samsoir/xearthlayer/issues/101))
- **version.json** atomic updates via GitHub Contents API, eliminating push race condition

### Removed

- **XGPS2/ForeFlight UDP telemetry** — replaced by X-Plane Web API ([#79](https://github.com/samsoir/xearthlayer/issues/79))
- **Online network position sources** (VATSIM, IVAO, PilotEdge) — redundant with Web API ([#79](https://github.com/samsoir/xearthlayer/issues/79))
- **Circuit breaker and FUSE load monitor** — replaced by SimState from Web API ([#79](https://github.com/samsoir/xearthlayer/issues/79))
- **Boundary monitors** — replaced by sliding prefetch box ([#94](https://github.com/samsoir/xearthlayer/issues/94))
- **Config keys**: `udp_port`, `online_network.*`, `circuit_breaker_*`, `trigger_distance`, `load_depth_lat`, `load_depth_lon`, `forward_margin`, `behind_margin` ([#79](https://github.com/samsoir/xearthlayer/issues/79), [#94](https://github.com/samsoir/xearthlayer/issues/94))
- **Legacy service constructors**: `new()`, `with_disk_profile()`, `with_runtime()`, `with_cache_bridges()` ([#91](https://github.com/samsoir/xearthlayer/issues/91))

## [0.3.1] - 2026-03-13

> **Note**: Major release featuring GPU-accelerated DDS encoding, a complete rewrite of the prefetch system to a boundary-driven model, and extensive stability and performance improvements across the pipeline.

### Added

- **GPU-Accelerated DDS Encoding** ([#67](https://github.com/samsoir/xearthlayer/issues/67)): Optional GPU compute shader pipeline for DDS texture compression
  - `GpuEncoderChannel` — channel-based GPU encoding architecture eliminating Mutex contention
  - `WgpuCompressor` — wgpu/WGSL compute shaders via `block_compression` crate (ISPC kernels ported to GPU)
  - Dedicated GPU worker task receives encode requests via `mpsc` channel
  - GPU device selection via `texture.gpu_device` config setting
  - Compressor backend selection: `software`, `ispc`, or `gpu` via `texture.compressor` config setting
  - Queue depth diagnostic logging for GPU worker monitoring
  - Requires `--features gpu-encode` build flag

- **ISPC SIMD Block Compressor** ([#58](https://github.com/samsoir/xearthlayer/issues/58)): High-performance CPU-based DDS compression
  - Intel ISPC-optimized BC1/BC3 compression via `intel_tex_2` crate
  - Significantly faster than pure-Rust software compressor
  - Now the default compressor backend

- **Boundary-Driven Prefetch System** ([#58](https://github.com/samsoir/xearthlayer/issues/58)): Complete rewrite of the predictive tile caching model
  - `SceneryWindow` — three-window model (XP Window, XEL Window, Retained) derived from empirical X-Plane measurements
  - `BoundaryMonitor` — position-based DSF boundary edge detection (row and column axes)
  - `BoundaryStrategy` — converts boundary crossings to target DSF region lists for prefetch
  - Asymmetric loading depth: 3 rows × 3-4 cols (lat crossings), 2 cols × 3-4 rows (lon crossings)
  - Dynamic longitude column computation via `lon_tiles_for_latitude()` utility
  - Region completion tracking with staleness timeout
  - World rebuild detection in SceneryWindow
  - Retention inference and eviction of stale PrefetchedRegion and cached_tiles outside retained window

- **Transition Throttle** ([#62](https://github.com/samsoir/xearthlayer/issues/62)): Smooth prefetch ramp-up after ground-to-cruise transition
  - Phase-driven fraction throttle with configurable grace period and ramp duration
  - MSL-based phase release (transition completes at altitude)
  - `IntegerRangeSpec` and `FloatRangeSpec` config validators

- **GeoIndex Geospatial Reference Database** ([#51](https://github.com/samsoir/xearthlayer/issues/51)): Type-keyed, region-indexed spatial lookup
  - `PatchCoverage` layer — tracks which 1°×1° DSF regions are owned by scenery patches
  - `RetainedRegion` layer — tracks regions in SceneryWindow's retained set
  - `PrefetchedRegion` layer — four-state model (InProgress, Prefetched, NoCoverage, absent)
  - Atomic bulk loading via `populate()` with RwLock + DashMap sharding
  - Used by FUSE (`is_geo_filtered`), prewarm, and prefetch for patch region exclusion

- **Online Network Position Source** ([#52](https://github.com/samsoir/xearthlayer/issues/52)): Aircraft position from online ATC networks
  - VATSIM, IVAO, and PilotEdge support via REST API polling
  - Configurable pilot ID and poll interval
  - Debug logging for data feed health monitoring
  - Integrates with `StateAggregator` for accuracy-based source selection

- **Chrome Trace Profiling**: Performance analysis via `--profile` flag
  - Non-blocking writer with fuse3 trace noise filtering
  - Dedicated target for surgical trace filtering
  - Instrument coverage on `BuildAndCacheDdsTask`
  - `make` targets for profiling builds (`--features profiling`)

- **Prefetch Diagnostics** ([#58](https://github.com/samsoir/xearthlayer/issues/58), [#59](https://github.com/samsoir/xearthlayer/issues/59)):
  - Boundary crossing and region targeting diagnostic logging
  - Per-origin FUSE cache hit rate tracking with double-counting fix
  - Thousand separators in telemetry display for readability

- **CI/CD Improvements**:
  - GPU feature compilation check in CI pipeline ([#74](https://github.com/samsoir/xearthlayer/pull/74))
  - `xearthlayer-gpu` artifact in release pipeline
  - `chore/*` branch pattern added to CI triggers

- **Community Standards** ([#55](https://github.com/samsoir/xearthlayer/pull/55)):
  - Contributing guide (`CONTRIBUTING.md`)
  - Security policy (`SECURITY.md`)
  - Pull request template
  - Code of conduct

### Fixed

- **Priority Inversion in Job Executor** ([#56](https://github.com/samsoir/xearthlayer/issues/56)): Pipeline-balanced concurrency and resource-aware backpressure
  - Network pool rebalanced: `clamp(ceil(cpu*1.5), 8, 64)` — pipeline-balanced with CPU pool
  - Backpressure uses actual resource pool utilization (`executor_load()`) instead of channel pressure
  - Prefetch quota and FUSE resilience improvements
  - Scene load time reduced from 8m30s to 3m20s with 100+ tiles/sec prefetch throughput

- **Circuit Breaker Self-Tripping** ([#59](https://github.com/samsoir/xearthlayer/issues/59)): Circuit breaker no longer blocks prefetch during cruise
  - Switched from FUSE request counting (which included harmless cache hits) to resource pool utilization
  - Removed dead `record_request()` from FUSE read path
  - Deduplicated TileCoords in `get_tiles_for_region`

- **Prewarm Cache Miss** ([#63](https://github.com/samsoir/xearthlayer/issues/63)): Progress bar rebased on tiles needing generation
  - Previously counted all tiles including those already cached, showing misleading progress

- **Water Mask DDS Guard** ([#68](https://github.com/samsoir/xearthlayer/issues/68)): Prevent virtual DDS generation for water mask textures
  - FUSE no longer attempts to generate DDS for water mask files

- **Cache Count Formatting** ([#70](https://github.com/samsoir/xearthlayer/issues/70)): Wired `format_count` into cache hit/miss display

- **Disk Cache Startup Performance** ([#46](https://github.com/samsoir/xearthlayer/issues/46)): Restructured disk cache into region subdirectories
  - Region-based layout (1°×1° DSF subdirs, e.g., `+33-119/`) replaces flat directory
  - Parallel scanning via rayon over region directories for fast startup

- **Patch Region Handling** ([#51](https://github.com/samsoir/xearthlayer/issues/51)):
  - Fixed geo-filter region calculation and added package fallthrough
  - Removed DDS gate in patched regions
  - Fixed GO2 zoom parsing
  - Prewarm now checks disk for existing DDS tiles before generating
  - Region-level ownership for FUSE, prewarm, and prefetch

- **Overlay Union Behavior** ([#45](https://github.com/samsoir/xearthlayer/issues/45)): Use consolidated overlay for install/remove/update

- **Packages List Hang** ([#47](https://github.com/samsoir/xearthlayer/pull/47)): Fixed hang in patches list command (contributed by [@mmaechtel](https://github.com/mmaechtel))

- **HTTP Concurrency**: Raised FD limit at startup, restored 1024 HTTP permits after FD exhaustion fix

- **CLI Improvements**: Moved `raise_fd_limit` after logging init; `--debug` and `--profile` flags now combine correctly

### Changed

- **Prefetch Architecture Rewrite** ([#58](https://github.com/samsoir/xearthlayer/issues/58)): Boundary-driven model replaces band/cone-based approach
  - SceneryWindow locked to configured dimensions based on empirical measurements (3° lat × 3°/cos(lat) lon)
  - Configurable: `load_depth_lat=3`, `load_depth_lon=2`, `trigger_distance=1.5`, `default_window_rows=3`, `window_lon_extent=3.0`
  - Prewarm grid changed from square to rectangular: `grid_rows=3`, `grid_cols=4`

- **Coordinator Core Refactored** ([#73](https://github.com/samsoir/xearthlayer/pull/73)): Extracted into focused modules
  - Filtering, execution, and status extracted to separate modules
  - Test mocks moved to `test_support` module

- **Network Pool Sizing** ([#56](https://github.com/samsoir/xearthlayer/issues/56)): Cap raised from 48 to 64 concurrent tiles

- **Log Verbosity** ([#50](https://github.com/samsoir/xearthlayer/pull/50)): Per-request log messages demoted from INFO to DEBUG

- **Config Split**: `config/file.rs` and `service/orchestrator.rs` split into submodules for maintainability

### Removed

- **Dead Code Audit** ([#75](https://github.com/samsoir/xearthlayer/pull/75)): Removed dead code and unused `allow(dead_code)` annotations
- **Legacy Prefetch Components** ([#58](https://github.com/samsoir/xearthlayer/issues/58)): Removed `CruiseStrategy`, `BandCalculator`, `BoundaryPrioritizer`, `TurnDetector` (superseded by boundary-driven model)
- **Dead FUSE Code** ([#59](https://github.com/samsoir/xearthlayer/issues/59)): Removed unused `record_request()` from FUSE read path

### Deprecated

- **Configuration Keys**: The following keys are deprecated (run `xearthlayer config upgrade` to migrate):
  - `prefetch.load_depth` — replaced by `prefetch.load_depth_lat` and `prefetch.load_depth_lon`
  - `prefetch.default_window_cols` — now computed dynamically from latitude
  - `prewarm.grid_size` — replaced by `prewarm.grid_rows` and `prewarm.grid_cols`
  - Legacy band-based prefetch settings replaced by boundary-driven settings

### Documentation

- GPU acceleration documentation and build options
- Updated adaptive prefetch design to v2.0 — boundary-driven model
- X-Plane scenery loading whitepaper updated to v1.1 and v1.2
- GPU channel architecture design and implementation plan
- GeoIndex design documentation
- Transition ramp design speclet
- Boundary-driven prefetch implementation plan
- Compressed flight test logs for scenery loading research
- Updated CLAUDE.md with current architecture and concurrency limits
- Updated README with GPU encoding feature

### Upgrade Notes

**New `config.ini` settings for v0.3.1:**

```ini
[texture]
# Compressor backend: software, ispc, or gpu (requires --features gpu-encode)
compressor = ispc
# GPU device selection (optional, for multi-GPU systems)
# gpu_device = 0

[prefetch]
# Boundary-driven prefetch (replaces band-based settings)
load_depth_lat = 3        ; DSF rows to load on latitude boundary crossing
load_depth_lon = 2        ; DSF cols to load on longitude boundary crossing
trigger_distance = 1.5    ; Degrees from window edge to trigger prefetch
default_window_rows = 3   ; Scenery window height in DSF rows
window_lon_extent = 3.0   ; Scenery window longitude extent in degrees

[prewarm]
# Rectangular grid (replaces square grid_size)
grid_rows = 3             ; DSF rows to prewarm around airport
grid_cols = 4             ; DSF cols to prewarm around airport

[online_network]
# Online ATC network position (VATSIM/IVAO/PilotEdge)
enabled = false
# pilot_id =              ; Your CID/VID on the network
# poll_interval_secs = 15
```

**Optional GPU encoding (requires build flag):**

```bash
# Build with GPU encoding support
cargo build --release --features gpu-encode

# Configure in config.ini
[texture]
compressor = gpu
```

Run `xearthlayer config upgrade` to automatically add new settings with defaults.

### Acknowledgements

- Thanks to [@mmaechtel](https://github.com/mmaechtel) for fixing the packages list hang ([#47](https://github.com/samsoir/xearthlayer/pull/47)) and for extensive testing and verification throughout this release

## [0.3.0] - 2026-02-04

> **Note**: This is a major release introducing the Adaptive Prefetch System and a complete rewrite of the execution core.

### Added

- **Adaptive Prefetch System**: Self-calibrating tile prediction that eliminates scenery loading stutters
  - Predicts which tiles X-Plane will request based on position, heading, and empirically-observed loading patterns
  - Self-calibrates during initial scene load by measuring tile generation throughput
  - **Flight phase detection**: Ground (< 40kt) vs Cruise mode with different strategies
  - **GroundStrategy**: Ring-based prefetching around aircraft position
  - **CruiseStrategy**: Track-based band prefetching ahead of heading, matching X-Plane's actual band-loading behavior
  - **Mode selection**: Aggressive (>30 tiles/sec), Opportunistic (10-30), or Disabled based on system performance
  - Pauses during scene loading via circuit breaker to avoid interfering with on-demand requests
  - See `docs/dev/adaptive-prefetch-design.md` for full design

- **Job Executor Framework**: Complete rewrite of the execution core enabling adaptive prefetch
  - Async, non-blocking execution replaces legacy `spawn_blocking` pipeline
  - **Priority scheduling**: `ON_DEMAND` (100) > `PREFETCH` (0) > `HOUSEKEEPING` (-50)
  - **Resource pools**: Semaphore-based concurrency limits by type (Network, CPU, DiskIO)
  - **Job concurrency groups**: Limits concurrent DDS generation jobs to balance pipeline stages
  - **Cancellation support**: Via `CancellationToken` for clean shutdown and job control
  - **Child job spawning**: Prefetch spawns individual DDS generation jobs
  - **Stall detection watchdog**: Warns when executor appears stuck with pending work
  - Modular design decomposed into 8 focused modules
  - See `docs/dev/job-executor-design.md` for architecture

- **Aircraft Position & Telemetry (APT) Module**: Real-time flight data integration
  - Receives UDP telemetry from X-Plane via ForeFlight protocol (port 49002)
  - Flight path tracking with heading calculation from position history
  - Aggregates telemetry from multiple sources with authoritative track selection
  - Dashboard integration showing GPS status and telemetry source

- **Scene Tracker**: Empirical X-Plane request monitoring
  - Tracks aggregate FUSE request load for circuit breaker
  - Detects scene loading events to pause prefetch
  - Shared load counter across all mounted services

- **Self-Contained Cache Services**: Improved cache lifecycle management
  - `CacheLayer` encapsulates memory + disk caches with internal lifecycle
  - In-memory LRU index for O(1) cache tracking without filesystem scanning
  - Garbage collection runs as executor job - async, cancellable, yields to high-priority work
  - Cache bridges for executor integration (`MemoryCacheBridge`, `DiskCacheBridge`)

- **Integration Tests**: Comprehensive executor test coverage
  - Tests for job execution, sequential tasks, concurrent jobs
  - Tests for kill signal cancellation, error policies, graceful shutdown
  - Tests for zero-task edge case

### Fixed

- **Directory Listing (#38)**: `ls` now works in FUSE mounted directories
  - Implemented `opendir` and `readdirplus` operations
  - Proper directory handle management

- **Skip Installed Ortho Tiles (#39)**: Prefetch no longer downloads tiles already on disk
  - Checks `OrthoUnionIndex` before submitting tiles for download
  - Covers both user-installed ortho packages and patches

- **Disk Cache Size Reporting**: Fixed metrics showing inflated cache size
  - Root cause: `populate_from_disk()` double-counted when called twice during startup
  - Root cause: Reporter formula `initial + written - evicted` accumulated drift
  - Replaced with authoritative absolute value from LRU index via `DiskCacheSizeUpdate` events
  - Cache size now matches OS-reported disk usage across restarts

- **Request Coalescing**: Prevents duplicate work for same tile
  - Concurrent requests for the same tile share a single generation job

- **Panic with Zero Tasks**: Jobs with 0 tasks no longer panic
  - Fixed `drain(..1)` on empty vector in CacheGcJob

- **APT Debug Logging Panic**: Resolved crash when debug logging enabled
  - Fixed format string issue in airport coordinate logging

### Changed

- **Executor Architecture**: Decomposed monolithic executor into focused modules
  - `core.rs`: JobExecutor struct and main event loop
  - `config.rs`: ExecutorConfig and public constants
  - `submitter.rs`: JobSubmitter and SubmittedJob
  - `active_job.rs`: ActiveJob state and TaskCompletion
  - `lifecycle.rs`: Job/task lifecycle management
  - `dispatch.rs`: Task dispatching to workers
  - `signals.rs`: Signal processing (pause, resume, stop, kill)
  - `watchdog.rs`: StallWatchdog for stall detection

- **Metrics Architecture**: 3-layer event-based telemetry
  - Fire-and-forget emission pattern
  - Disk read tracking for cache diagnostics
  - Disk cache size tracked via authoritative `DiskCacheSizeUpdate` events from LRU index
  - Sparkline consolidation across widgets

- **TUI Dashboard**: Improved queue display and layout
  - Active Tiles consolidated into Scenery System as QUEUE column
  - Tiles coalesced by 1-degree coordinate with progress averaging
  - Queue sorted by progress descending (tiles about to complete shown first)
  - Consistent 3-char padding across all panels

- **Service Initialization**: Consolidated startup via `ServiceOrchestrator`
  - Eliminated duplicate initialization paths
  - Proper metrics ordering with cache lifecycle

- **Prefetch System**: Removed legacy prefetchers
  - Heading-aware and radial prefetchers replaced by adaptive system
  - Single `AdaptivePrefetchCoordinator` handles all flight phases

### Removed

- **Legacy Sync Download Pipeline**: ~500 lines of code removed
  - Removed `tile/` module (TileOrchestrator, ParallelTileGenerator)
  - Removed `orchestrator/` module (DownloadOrchestrator)
  - Replaced by async Job Executor Framework

- **Deprecated MountManager Methods**: Cleaned up unused mount operations

- **Deprecated UI Widgets**: Removed obsolete dashboard components

- **Dead Code**: Removed unused `retry_counts` field from ActiveJob

- **Legacy Disk Eviction Daemon**: Superseded by job-based GC via `CacheGcJob`

### Deprecated

- **Configuration Keys**: The following `pipeline.*` keys are deprecated
  - Use `executor.*` equivalents instead
  - Run `xearthlayer config upgrade` to migrate

### Documentation

- `docs/dev/adaptive-prefetch-design.md` - Prefetch system design with empirical findings
- `docs/dev/xplane-scenery-loading-whitepaper.md` - X-Plane loading behavior research
- `docs/dev/job-executor-design.md` - Executor framework architecture
- `CLAUDE.md` - Project guidelines for AI-assisted development

### Upgrade Notes

**New `config.ini` settings for v0.3.0:**

```ini
[executor]
# Resource pool configuration
max_concurrent_tasks = 128
job_channel_capacity = 256

# Job concurrency limits (balances pipeline stages)
tile_generation_limit = 40
```

**Breaking Changes:**

- `pipeline.*` configuration keys no longer used (replaced by `executor.*`)
- Legacy `TileGenerator` API removed (use `DdsClient` trait)
- `run_eviction_daemon` deprecated (GC now internal to `DiskCacheProvider`)

Run `xearthlayer config upgrade` to automatically migrate configuration.

### Notes for Testers

The new Job Executor Framework is aggressive with system resources by design — it
maximizes CPU, network, and disk I/O utilization to minimize scene loading times.
If you experience instability in X-Plane or XEarthLayer:

1. Run `xearthlayer diagnostics` and include the system report
2. Collect the X-Plane `Log.txt` and the XEarthLayer log output
3. Report the issue at https://github.com/samsoir/xearthlayer/issues
4. Running with `xearthlayer run --debug` provides additional diagnostic output

## [0.2.12] - 2026-01-10

> **Note**: v0.2.11 was skipped due to a release infrastructure issue.

### Added

- **Consolidated FUSE Mounting**: Single mount point for all ortho sources
  - All ortho packages and patches merged into one FUSE mount (`zzXEL_ortho`)
  - `OrthoUnionIndex` provides efficient merged index with priority-based collision resolution
  - Patches (`_patches/*`) always take priority over regional packages
  - Parallel source scanning via rayon for fast index building
  - Index caching with automatic mtime-based invalidation

- **Tile Patches Support**: Custom mesh/elevation from airport add-ons
  - Place scenery folders in `~/.xearthlayer/patches/`
  - Patches with `Earth nav data/` containing DSF files are automatically discovered
  - Patches override regional package tiles for the same coordinates
  - See `docs/dev/index-building-optimization.md` for details

- **Circuit Breaker for Prefetch**: Intelligent prefetch throttling during scene loading
  - Detects X-Plane scene loading via FUSE request rate spikes
  - Pauses prefetch when load exceeds threshold to reduce resource contention
  - Three states: Closed (normal), Open (paused), Half-Open (testing recovery)
  - Configurable threshold and timing via new config settings

- **Ring-Based Radial Prefetching**: Improved prefetch tile selection
  - Configurable tile radius for prefetch zone
  - Shared FUSE load counter across all mounted services

### Fixed

- **DDS Zoom Level Bug**: Fixed incorrect texture generation at wrong zoom levels
  - Previously hardcoded zoom level 18 for all DDS requests
  - Now correctly extracts zoom from DDS filename (`{row}_{col}_ZL{zoom}.dds`)
  - Fixes terrain texture mismatches and visual artifacts

- **Index Building Performance**: Lazy resolution for terrain/textures directories
  - Skips pre-scanning of large `terrain/` and `textures/` folders
  - Resolves file paths on-demand during FUSE operations
  - Dramatically reduces startup time for large scenery packages

### Changed

- **FUSE3 System Architecture**: Major refactoring for maintainability
  - New shared traits module (`fuse3/shared.rs`)
  - `FileAttrBuilder` trait for unified metadata conversion
  - `DdsRequestor` trait for common DDS request handling
  - Eliminated ~650 lines of duplicated code across FUSE filesystems

- **Prefetch Configuration**: New circuit breaker settings
  - `prefetch.circuit_breaker_threshold` - FUSE requests/sec to trigger (default: 50)
  - `prefetch.circuit_breaker_open_ms` - Pause duration in milliseconds (default: 500)
  - `prefetch.circuit_breaker_half_open_secs` - Recovery test interval (default: 2)
  - `prefetch.radial_radius` - Tile radius for prefetch zone (default: 120)

- **Log Verbosity**: Moved high-volume tile request logs from INFO to DEBUG
  - Reduces log noise during normal operation
  - Use `--debug` flag to see detailed tile request logging

### Removed

- **Deprecated Prefetch Setting**: `prefetch.circuit_breaker_open_secs`
  - Replaced by `prefetch.circuit_breaker_open_ms` for finer control

### Upgrade Notes

**New `config.ini` settings for v0.2.12:**

```ini
[prefetch]
# Circuit breaker settings (pause prefetch during X-Plane scene loading)
circuit_breaker_threshold = 50     ; FUSE requests/sec threshold
circuit_breaker_open_ms = 500      ; Pause duration in milliseconds
circuit_breaker_half_open_secs = 2 ; Recovery test interval

# Radial prefetch tile radius
radial_radius = 120                ; Tiles in each direction (max: 255)
```

**Patches directory setup:**

To use custom mesh/elevation from airport add-ons:

1. Create the patches directory: `mkdir -p ~/.xearthlayer/patches/`
2. Copy your scenery folders into it (e.g., `KDEN_Mesh/`)
3. Each patch must contain `Earth nav data/` with DSF files
4. Patches are automatically discovered on next `xearthlayer run`

Run `xearthlayer config upgrade` to automatically add new settings with defaults.

## [0.2.10] - 2026-01-02

### Added

- **Setup Wizard**: Interactive first-time configuration (`xearthlayer setup`)
  - Detects X-Plane 12 Custom Scenery folder automatically
  - Auto-detects system hardware (CPU, memory, storage type)
  - Recommends optimal cache settings based on hardware
  - Configures package and cache directories

- **Default-to-Run Behavior**: Running `xearthlayer` without arguments starts the service
  - Same as `xearthlayer run`
  - Streamlined onboarding for new users

- **Coverage Map Generator**: Visualize package tile coverage (`xearthlayer publish coverage`)
  - Static PNG maps with light/dark themes (`--dark`)
  - Interactive GeoJSON maps for GitHub rendering (`--geojson`)
  - Configurable dimensions for PNG output

- **Zoom Level Deduplication**: Remove overlapping tiles to eliminate Z-fighting
  - `xearthlayer publish dedupe` command
  - Priority modes: highest, lowest, or specific zoom level
  - Dry-run and tile filtering support
  - Gap protection prevents creating coverage holes

- **Coverage Gap Analysis**: Identify missing tiles in packages
  - `xearthlayer publish gaps` command
  - JSON and text output formats
  - Filter by specific tile coordinates

- **GitHub Releases Publishing Runbook**: Step-by-step documentation
  - Complete workflow for package publishing via GitHub Releases
  - Website sync integration with automatic update triggers

### Changed

- **Default Library URL**: Now points to `https://xearthlayer.app/packages/`
  - No configuration required for new installations
  - Existing configs can use `xearthlayer config upgrade` to update

- **System Detection**: Moved from CLI to core library
  - Hardware detection now reusable by future GTK4 UI
  - Same SystemInfo struct for all frontends

### Documentation

- Updated getting started guide with setup wizard instructions
- Added configuration reference for new settings
- Improved command documentation with examples
- Added website sync automation documentation

## [0.2.9] - 2025-12-28

### Added

- **Disk Cache Eviction Daemon**: Background task enforcing disk cache size limits
  - Runs every 60 seconds via async tokio task
  - Immediate eviction check on startup
  - LRU eviction based on file modification time (mtime)
  - Evicts to 90% of limit to leave headroom for new writes
  - Diagnostic logging for troubleshooting cache issues

- **SceneryIndex Persistent Cache**: Dramatically faster startup times
  - Caches scenery tile index to `~/.cache/xearthlayer/scenery_index.bin`
  - Cache validated against package list on each startup
  - Rebuilds automatically when packages change
  - Reduces startup from 30+ seconds to <1 second on subsequent launches

- **SceneryIndex CLI Commands**: Manage the scenery index cache
  - `xearthlayer scenery-index status` - Show cache status and tile counts
  - `xearthlayer scenery-index update` - Force rebuild from installed packages
  - `xearthlayer scenery-index clear` - Delete cache file

- **Cold-Start Prewarm**: Pre-populate cache before X-Plane starts loading
  - New `--airport <ICAO>` flag for `xearthlayer run`
  - Loads tiles within configurable radius (default 100nm) of departure airport
  - Runs in background after scenery index loads
  - Press 'c' to cancel prewarm and proceed to flight
  - Configure radius via `prewarm.radius_nm` in config.ini

- **Dashboard Loading State**: Visual feedback during startup
  - Shows scenery index building progress (packages scanned, tiles indexed)
  - Displays "Cache loaded" message when using cached index
  - Smooth transition to running state when ready

### Fixed

- **Disk Cache Size Enforcement**: Cache now respects configured limits
  - Previously, disk cache would grow unbounded (design existed but wasn't implemented)
  - Eviction daemon now actively removes oldest tiles when over limit

- **Config Upgrade Detection**: Properly identifies deprecated and unknown keys
  - `xearthlayer config upgrade` now correctly detects all config issues
  - Fixed false negatives where deprecated keys were not flagged

- **Airport Coordinate Parsing**: Fixed prewarm searching wrong locations
  - Corrected lat/lon parsing from apt.dat files
  - Fixed potential deadlock during prewarm initialization

### Changed

- **Dual-Zone Prefetch Architecture**: Configurable inner and outer boundaries
  - `prefetch.inner_radius_nm` (default 85nm) - Inner boundary of prefetch zone
  - `prefetch.outer_radius_nm` (default 95nm) - Outer boundary of prefetch zone
  - Replaced single distance setting with explicit zone boundaries
  - See updated docs for zone configuration guidance

- **Dashboard Modularization**: Refactored into focused submodules
  - Improved maintainability and testability
  - No user-visible changes

- **Concurrency Limiter Naming**: Clearer internal naming for debugging
  - HTTP limiter, CPU limiter, Disk I/O limiter now consistently named
  - Helps identify bottlenecks in logs

- **Prewarm Radius**: Reverted from 300nm to 100nm default
  - 100nm matches X-Plane's standard DSF loading radius
  - Larger radius wastes bandwidth on tiles X-Plane won't request

### Removed

- **Deprecated Prefetch Settings**: Cleaned up unused configuration
  - Removed `prefetch.prediction_distance_nm` (replaced by inner/outer radius)
  - Removed `prefetch.time_horizon_secs` (no longer used)

### Upgrade Notes

**Recommended `config.ini` changes for v0.2.9:**

```ini
[prefetch]
# New dual-zone settings (replace prediction_distance_nm if present)
inner_radius_nm = 85
outer_radius_nm = 95

[prewarm]
# Optional: adjust prewarm radius for Extended DSFs
radius_nm = 100    ; Default covers standard DSF loading
; radius_nm = 150  ; Use for Extended DSFs setting
```

Run `xearthlayer config upgrade` to automatically add new settings with defaults.

## [0.2.8] - 2025-12-27

### Added

- **Heading-Aware Prefetch**: Intelligent tile prefetching based on aircraft heading and flight path
  - Prediction cone prefetches tiles ahead of aircraft in direction of travel
  - Graceful degradation to radial prefetch when telemetry unavailable
  - Configurable cone angle (default 45°) and prefetch zone (85-95nm from aircraft)
  - Strategy selection via `prefetch.strategy` setting (auto/heading-aware/radial)

- **Multi-Zoom Prefetch (ZL12)**: Prefetch distant terrain at lower resolution
  - ZL12 tiles reduce stutters at the ~90nm scenery boundary
  - Separate configurable zone (88-100nm) for distant terrain
  - Toggle via `prefetch.enable_zl12` setting

- **Configuration Auto-Upgrade**: Safely update config files when new settings are added
  - New `xearthlayer config upgrade` command with `--dry-run` preview mode
  - Creates timestamped backup before modifying configuration
  - Startup warning when config is missing new settings
  - Syncs all 43 ConfigKey entries with ConfigFile settings

- **Pipeline Control Plane**: Improved job management and health monitoring
  - Semaphore-based concurrency limiting prevents resource exhaustion
  - Stall detection and automatic job recovery (default 60s threshold)
  - Health monitoring with configurable check intervals
  - Dashboard shows control plane status (Healthy/Degraded/Critical)

- **Quit Confirmation**: Prevents accidental X-Plane crashes from premature exit
  - Press 'q' twice or Ctrl+C twice to confirm quit
  - Warning message explains potential impact on X-Plane

- **Dashboard Improvements**: Enhanced real-time monitoring
  - GPS status indicator shows telemetry source (UDP/FUSE/None)
  - Prefetch mode display (Heading-Aware/Radial)
  - Grid layouts with section titles for better organization
  - On-demand tile request instrumentation

- **Predictive Tile Caching**: X-Plane 12 telemetry integration
  - ForeFlight protocol UDP listener (port 49002)
  - FUSE-based position inference as fallback
  - TTL tracking prevents re-requesting failed tiles

### Fixed

- **Apple Maps Authentication**: Token race condition and missing headers
  - Added Origin and Referer headers required by Apple's tile server
  - Fixed token refresh race condition during concurrent requests
  - Improved token refresh logging and status tracking

- **Memory Cache Overflow**: Shared cache across multiple packages
  - Cache size now correctly tracked across all mounted scenery packages

- **Coordinate Calculation Bug**: Scenery-aware prefetch tile positioning
  - Fixed incorrect tile coordinates causing cache misses

- **FUSE Unmount Race Condition**: Orphaned mounts on shutdown
  - Proper synchronization prevents mount table corruption

- **First-Cycle Rate Limiting**: Prefetch now respects rate limits from startup

### Changed

- **Async Cache Implementation**: Replaced blocking synchronization primitives
  - `MemoryCache` now uses moka async cache instead of std::sync::Mutex
  - `InodeManager` uses DashMap instead of blocking Mutex
  - Eliminates potential deadlocks under high concurrency

- **HTTP Concurrency Ceiling**: Hard limit of 256 concurrent requests
  - Prevents provider rate limiting (HTTP 429) and cascade failures
  - Configurable via `pipeline.max_http_concurrent` (64-256 range)

- **Configurable Radial Radius**: `prefetch.radial_radius` setting
  - Default 3 (7×7 = 49 tiles), adjustable for bandwidth/coverage tradeoff

### Performance

- **Permit-Bounded Downloads**: Semaphore-based download limiting with panic recovery
- **Request Coalescing**: Control plane deduplicates concurrent requests for same tile
- **Prefetch Concurrency Limiting**: Dedicated limiter prevents prefetch from starving on-demand requests

## [0.2.7] - 2025-12-21

### Fixed

- **Deadlock with Cached Chunks**: Fixed system freeze when loading scenery with partially cached tiles
  - Root cause: Unlimited assembly tasks monopolized blocking thread pool, starving disk I/O and encode stages
  - Solution: Added concurrency limiter to assembly stage and merged with encode into shared CPU limiter

### Added

- **Storage-Aware Disk I/O Profiles**: Automatic detection and tuning of disk I/O concurrency based on storage type
  - Auto-detection via `/sys/block/<device>/queue/rotational` on Linux
  - HDD profile: Conservative concurrency (1-4 ops) for seek-bound devices
  - SSD profile: Moderate concurrency (32-64 ops) - default fallback
  - NVMe profile: Aggressive concurrency (128-256 ops) for high-performance drives
  - Configurable via `cache.disk_io_profile` setting (auto/hdd/ssd/nvme)

- **Shared CPU Limiter with Over-Subscription**: Improved CPU utilization during tile generation
  - Merged assemble and encode stages into single shared limiter
  - Formula: `max(num_cpus * 1.25, num_cpus + 2)` keeps cores busy during brief I/O waits
  - Prevents blocking thread pool exhaustion while maximizing throughput

### Changed

- Disk I/O concurrency now tuned per storage type instead of fixed formula
- Assembly and encode stages share concurrency limit instead of separate limiters

## [0.2.6] - 2025-12-19

### Added

- **Additional Imagery Providers**: Four new satellite imagery sources
  - Apple Maps - High quality imagery with automatic token acquisition via DuckDuckGo MapKit
  - ArcGIS World Imagery - ESRI's global satellite imagery service (no API key required)
  - MapBox Satellite - High resolution imagery (requires free access token)
  - USGS Orthoimagery - Excellent quality imagery for United States coverage

- **Disk I/O Concurrency Limiting**: Prevents file descriptor exhaustion under heavy load
  - Semaphore-based rate limiting for FUSE file reads and directory operations
  - Configurable scaling formula: `min(num_cpus * 16, 256)` concurrent operations
  - Addresses potential crashes during X-Plane scene loading with warm cache

- **Debug Logging Flag**: New `--debug` flag for `xearthlayer run` command
  - Enables debug-level logging for troubleshooting
  - Useful for diagnosing issues in the field without modifying config

### Changed

- HTTP client now supports Bearer token authentication (required for Apple Maps)
- Improved provider validation in configuration system

### Fixed

- Apple Maps token extraction updated for new DuckDuckGo JWT format
- Apple Maps authentication now uses proper Bearer token header

### Acknowledgements

- Thanks to [xjs36uk](https://forums.x-plane.org/profile/1171657-xjs36uk/) from the X-Plane.org forums for testing v0.2.5 and reporting the disk I/O concurrency issue

## [0.2.5] - 2025-12-15

### Changed

- Simplified CI workflow to single `make verify` job
- Redesigned release workflow with atomic publish process:
  - Creates draft release first
  - Uploads all artifacts (Linux binary, .deb, .rpm, AUR files)
  - Publishes release only after all assets uploaded successfully
- Uses GitHub CLI for release operations instead of third-party actions

### Fixed

- Release workflow race condition where release was published before assets uploaded
- CI/CD pipeline reliability issues with parallel async steps

## [0.2.0] - 2025-12-15

### Added

- **Async Pipeline Architecture**: Complete rewrite of the tile generation pipeline using async/await for dramatically improved performance and resource efficiency
  - Async FUSE filesystem implementation using fuse3 with multi-threaded I/O
  - Request coalescing to deduplicate concurrent requests for the same tile
  - HTTP concurrency limiter to prevent network stack exhaustion
  - Cooperative cancellation support for FUSE timeout handling
  - Two-tier caching with memory and disk layers

- **TUI Dashboard**: Real-time monitoring interface showing:
  - Pipeline metrics (requests, cache hits, downloads, errors)
  - Active job tracking with status indicators
  - Log output panel for debugging

- **Linux Distribution Packages**:
  - Debian/Ubuntu packages via cargo-deb
  - RPM packages for Fedora/RHEL/openSUSE
  - AUR package (PKGBUILD) for Arch Linux
  - Static musl binary for universal Linux compatibility

- **CI/CD Pipeline**:
  - GitHub Actions workflow for automated testing on PRs
  - Release workflow for building and publishing packages
  - Branch protection for main branch

### Changed

- Minimum supported Rust version is now 1.70
- Improved error handling throughout the pipeline
- Reduced log verbosity for routine operations (moved to DEBUG level)
- Refactored facade into smaller, testable units following Single Responsibility Principle

### Fixed

- Pipeline freeze when FUSE operations timeout ([#5](https://github.com/samsoir/xearthlayer/issues/5))
- TUI corruption from log output during DDS errors
- TUI dashboard display issues with metrics and job counters
- Memory cache sharing between pipeline stages
- DDS validation for malformed texture files

### Performance

- 10x+ improvement in tile generation throughput
- Eliminated thread pool exhaustion under heavy load
- Reduced memory usage through request coalescing
- Faster cache lookups with async I/O

## [0.1.0] - 2025-12-07

### Added

- Initial release of XEarthLayer
- Regional scenery package system for on-demand satellite imagery
- Package manager with download, install, and library management
- FUSE-based virtual filesystem for X-Plane integration
- Support for Bing Maps and Google Maps imagery providers
- DDS texture generation with BC1/BC3 compression and mipmaps
- Two-tier caching (memory + disk) for performance
- CLI interface with package and config management
- Ortho4XP scenery package compatibility

### Notes

- Linux support only (Windows and macOS planned for future releases)
- Requires FUSE3 for filesystem mounting

[Unreleased]: https://github.com/samsoir/xearthlayer/compare/v0.5.1...HEAD
[0.5.1]: https://github.com/samsoir/xearthlayer/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/samsoir/xearthlayer/compare/v0.4.8...v0.5.0
[0.4.8]: https://github.com/samsoir/xearthlayer/compare/v0.4.7...v0.4.8
[0.4.7]: https://github.com/samsoir/xearthlayer/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/samsoir/xearthlayer/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/samsoir/xearthlayer/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/samsoir/xearthlayer/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/samsoir/xearthlayer/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/samsoir/xearthlayer/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/samsoir/xearthlayer/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/samsoir/xearthlayer/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/samsoir/xearthlayer/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/samsoir/xearthlayer/compare/v0.2.12...v0.3.0
[0.2.12]: https://github.com/samsoir/xearthlayer/compare/v0.2.10...v0.2.12
[0.2.10]: https://github.com/samsoir/xearthlayer/compare/v0.2.9...v0.2.10
[0.2.9]: https://github.com/samsoir/xearthlayer/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/samsoir/xearthlayer/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/samsoir/xearthlayer/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/samsoir/xearthlayer/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/samsoir/xearthlayer/compare/v0.2.0...v0.2.5
[0.2.0]: https://github.com/samsoir/xearthlayer/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/samsoir/xearthlayer/releases/tag/v0.1.0
