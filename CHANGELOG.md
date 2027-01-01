# Changelog

## Unreleased

### Fixes

- On a link that is full all the time, such as with a video next to the page someone reads, pictures no longer wait longer and longer. The server measured the way to the viewer with pings that stood in the same queue, and allowed a longer queue the longer they took
- Downloading a folder with files over 4 GiB gives a zip that unzip, 7-Zip and Python can read. Before, they refused it
- With `--enable-resize`, two browser windows of different sizes no longer resize the desktop back and forth. A resize sent just before a disconnect can no longer reach the next connection
- With `--enable-resize`, the server no longer drops a request for the size the desktop had when a restart of the capture began
- The Python client's source archive on PyPI uses POSIX (pax) tar headers. PyPI is going to require them and warned about 0.5.0's GNU-style ones
- x264 with `--crf` below 1 no longer switches silently to lossless coding in a profile browsers don't decode. The encoder refuses to open with a message, and the automatic choice falls back to another encoder
- x264 with `--preset superfast` or slower and two or more encoder threads no longer reads memory that starfold has already freed, which could change the stream slightly from run to run. This affects 0.3.2 to 0.5.0, where two or more threads are the default from 8 CPUs up. The default preset, `ultrafast`, was never affected
- A VA-API driver that hangs no longer freezes the stream for good, and one that crashes no longer takes the server down: the experimental VA-API encoders now run in helper processes with 2 seconds for each picture, as Quick Sync does, and the stream goes on in software. A program that embeds `starfold::run` without `starfold::main` has no helpers, so VA-API is unavailable there
- A page opened as `http://localhost:6901` gets its video and audio on QUIC in Chrome, as one opened as `http://127.0.0.1:6901` already did. Before, they stayed on the WebSocket: for `localhost` Chrome tries QUIC on `[::1]` only, where starfold wasn't listening. By default the server now listens for QUIC on `[::1]` too, and with `--addr ::1` also on `127.0.0.1`, the only one Firefox tries. `--listen-quic HOST:PORT` still means that address alone
- The experimental VA-API encoders are checked by what they show: before one streams, its driver codes a short scrolling page, changes its bitrate on the way, and decodes it again, and the pictures have to look like the page. For AV1 only the shape of the stream is checked
- The experimental VA-API encoders open only on a device the startup probe verified for that codec, no longer on the first one that takes the session
- The experimental NVENC encoders use any NVIDIA GPU the startup probe verified for that codec, no longer always the first one. `/stats` shows each GPU with its PCI address
- On Linux and macOS, a hardware encoder probe that hangs in its driver now ends when the server is killed. Before, it stayed behind until the driver let go
- With `--encoder nvenc`, an NVIDIA driver that hangs or crashes no longer freezes or takes down the server: the experimental NVENC encoders now run in helper processes, as VA-API and Quick Sync do, and the stream goes on in software. A program that embeds `starfold::run` without `starfold::main` has no helpers, so NVENC is unavailable there. On Windows this needs Windows 10 1607 / Server 2016 or later
- With `--encoder mediafoundation`, a graphics driver that hangs or crashes no longer freezes or takes down the server: the experimental Media Foundation encoders now run in helper processes too. This needs Windows 10 1607 / Server 2016 or later, and `starfold::main` in a program that embeds starfold. A stream opens only on an encoder the startup probe verified for that codec
- The experimental Media Foundation encoders now get their settings, such as low latency, before the video format. Set after it, Windows' own H.264 encoder held pictures back; encoders of graphics cards may have done the same
- On Windows, text that a graphics driver prints no longer spoils the result of a hardware encoder probe or ends an encoder's helper, and a probe no longer waits for the driver's exit code, which could hang
- On a host with several GPUs, an experimental VA-API driver that hangs or crashes in the startup probe costs only its own GPU, no longer the others: each GPU is probed in its own process, all at once
- On Linux and macOS, a hardware encoder probe ends as soon as it has its result and no longer waits for the driver's exit handlers, which could hang
- When libaom chooses intra block copy over a palette in an AV1 key picture, it now encodes the block with the transform its cost estimate assumes (fix from upstream libaom)
- A viewer that acknowledged nothing for 4 s could stay without pictures until somebody else needed a keyframe, if a keyframe was sent to it at the very moment the server gave up waiting
- In Chrome, a new viewer sees the desktop as soon as its first picture arrives. The page used to hand that picture to its `<video>` too early and the browser dropped it: a screen on which nothing changed stayed black until the first sharpening pass, and for good with `--paintover-burst=0`. The same happened after a reconnect and after a codec switch. The embeddable client (`mount()`) shares the fix
- The page sets up audio after its first picture is drawn (after 2 s without one, or at the first click or key press) instead of before it. Opening the audio output could hold up the start of the video worker and the drawing of that picture
- On X11, the server no longer exits when the screen changes size and returns to the old one within a few milliseconds while it is being captured. It starts the capture again, as after any other size change
- On a link that loses many packets, a page whose QUIC connection did not come up within 1.5 s kept its video and audio on the WebSocket until it was reloaded, where lost packets hurt most. The page now gives QUIC up to 8 s, with the media on the WebSocket meanwhile, and tries again after a pause that grows from 1 s to 5 minutes, also when a QUIC connection ends. It moves to QUIC with the first picture that arrives there. The server sends a lost part of the handshake again after about 0.3 s, not 1 s, and limits how often a viewer may ask for a media connection
- When UDP stops getting through in the middle of a session, the picture no longer stays frozen for up to 30 s: the server moves a viewer's video and audio back to the WebSocket once QUIC has not answered for about 2 s while the WebSocket still does, and the page asks for that itself when the browser reports the connection gone. Other viewers of the same server no longer freeze with that viewer
- On a link that loses packets, a lost one no longer holds back the keys, clicks, scrolling and pointer moves that come after it: while the video is on QUIC, the page also sends a copy of them there, and the server takes whichever comes first, each once and in order. The same goes for the page's acknowledgements of pictures, which set the pace of the stream. With 5 % of the packets lost on a 40 ms round trip, 99 % of the keys reached the server within 21 ms. Before, that took 0.2 to 0.3 s. With `--read-only`, these copies are refused as on the WebSocket
- A key let go while a button of the page's toolbar has the focus is released on the desktop. Before, it stayed down, and an X11 desktop typed its letter again and again
- When the window loses focus right after Ctrl+V, before the page has sent the paste, the V no longer stays down on the desktop
- On a link that keeps losing packets, a lost picture no longer comes about 0.1 s late while somebody types or scrolls text: the server sends a browser on QUIC each picture that fits in one packet a second time, unless its answer is back within 10 ms, and the page takes whichever comes first. With 5 % of the packets lost on a 40 ms round trip, 95 % of the keys had their picture within 54 ms. Before, that took 150 ms. The server starts with this when packets get lost for the second time within 30 s and stops when none got lost for 30 s. Meanwhile text that scrolls takes up to twice the bandwidth
- On a link that loses packets, a lost picture over a WebSocket comes sooner when nothing is sent after it, such as while somebody types: once its answer is late, the server sends the page a short message, so that TCP notices the loss. At a 40 ms round trip a late picture then takes 136 instead of 184 ms
- Where a viewer comes in through a network device that refuses several packets at once, as Linux does for some tunnels, the first packets the server sent on QUIC after its start were lost, and on a fast network a page of text came up about 30 ms later. The server now sends them again at once, one by one
- On a slow link, the first keys of a session no longer wait behind a second key picture. A browser's video starts on the WebSocket and moves to QUIC a few hundred milliseconds later. It now goes on there with the next picture if the page can already be read, as with AV1; a page still too coarse to read, as x264's first one usually is, gets a key picture as before. Over 1 Mbit/s and a 40 ms round trip, half of the keys pressed in the first second on a page of text had their picture within 78 ms instead of 386 ms (AV1)
- On a slow link, video on QUIC overflows the link's own queue less often, which reduces lost packets and stutter: when packets seem to get lost behind that queue, the server keeps less on its way for some seconds, then tries more again. Of the video waiting to be sent, keyframes now go first and then the oldest picture, instead of all sharing the link
- On a slow link, the first sharpening pass over a new screen packed with text no longer comes out several times too large. With a bitrate cap (the default), such a screen leaves the x264 builds that apply starfold's patches so few bits at the default preset that they drop detail, and the server took the steps that bring it back for almost free. An answer to a key could then wait behind the pass. In live sessions of 60 s at 2 Mbit/s, turning such pages on a 4 vCPU Linux VM, passes of more than 1.5 times their budget right after a turn fell from 34 to 0 %, and the slowest answer to a key from 241 to 138 ms. The typical answer took as long as before. In return, a single picture can be up to 4 dB softer 1.5 s after a change at 2 Mbit/s, and catches up within 5 s
- In the x264 builds that apply starfold's patches, a sharpening pass at the default preset now ends at the bytes planned for it, and the next pass takes the rest. The plan counts every part of the screen at the same price, so a pass that reached a denser part could take a multiple and hold up the next key or page turn. With pages of text on a 2 Mbit/s link, the largest pass was 46 kB where 28 kB were planned, and is now 28 kB. A page that fills the screen is fully sharp about 0.1 s later there
- On QUIC with several stripes (`--stripes`, or a picture too large for the encoder), a key picture that replaced a stripe still under way could leave the video standing still until 32 more pictures had come. The page now stops waiting for such a stripe
- With AV1 in software (libaom), pages turned every few seconds no longer stay soft until just before the next one. After costly sharpening the server waits longer before the next, up to 2.4 s, even where every page had the time to get sharp anyway. It now stops waiting once three in a row had it. For pages turned every 3 s at 30 Mbit/s, the share of the time they are too soft to read well fell from 41 to 6 % in our runs, for no more bytes. At 1 Mbit/s, where the link holds the sharpening back, it stayed as it was. Pages turned at an uneven pace, every 2 to 6 s, get sharp sooner too, for up to 9 % more bytes
- With AV1 in software (libaom) on a LAN or another fast link, a page of text that replaces a still one can mostly be read with its first picture. Before, libaom took many of these pages for a scene change and coded them at its coarsest quantizer, so they came up blurred for about 0.15 s. The first picture is now about twice as large and comes a few milliseconds later. By default this applies to screens of up to 4 million pixels, such as 1080p and 1440p
- With AV1 in software (libaom) on a slow link, a page that changes by itself can now be read about as soon as one turned with a key. Sharpening used to bring one part of it after the other to its best, while the rest stayed as coarse as the first picture. Now the whole page becomes readable first. At 2 Mbit/s that takes 0.64 instead of 1.7 s in our runs, and at 10 Mbit/s 0.40 instead of 0.54 s. Such pages take 14 % more processor instructions in the server and end about 0.5 dB less sharp. With Page Down at 2 Mbit/s and a new page every 3 s, 36 instead of 46 of 48 pages reach full sharpness before the next one. On a LAN the first page after connecting can be read about 45 ms later
- With AV1 in software (libaom) on a slow link, video shows more pictures a second and scrolling text follows sooner. The server gives an encoder up to twice the target bitrate. x264 hardly uses that, but libaom does, so each picture took too long on its way and others were left out. Once the target is down to 2000 kbit/s, libaom now gets the target and no more, and while pictures come late each is made small enough for 30 a second. In our runs video went from 19 to 28 pictures a second at 2 Mbit/s and from 9 to 18 at 1 Mbit/s, where scrolling text now follows after 0.17 instead of 0.81 s. In return the picture is a little softer while it moves, though still sharper than with x264 on the same link, and the server codes more pictures, so it works more

### Features

- When someone opens a desktop on which nothing has changed for 0.15 s, the picture is sharpened as soon as the first one has arrived. Before, the server waited another 0.15 s, as it does after a change on screen. The same goes for a page that asks for a new key picture. In replays of our recordings at 30 Mbit/s, x264 and libaom reached 50 dB 0.1 s sooner, with the same number of bytes. At 2 Mbit/s nothing changes: there the first picture takes about that long to arrive
- The combined x264 build is now labelled GPL-3.0-or-later. x264 stays GPL-2.0-or-later. starfold's source and default build stay MIT
- Releases now attach libaom, its patches and the locked Rust crates, adding about 35 MB per release
- With starfold's patched x264 at the default preset and with a bitrate cap (the default), sharpening a still screen after a key picture no longer starts with a row of empty updates. In our recordings at 1 to 8 Mbit/s there were up to 13, each waiting for the viewer's answer to the last, and now there is at most one
- The x264 builds use less CPU when little of the screen changes. On a 4 vCPU Linux VM, typing and small windows took 19 to 39 % less encode time and CPU. Scrolling, video and games were unchanged within the noise
- The x264 builds do less work for the parts of the screen that stay still, with the same stream byte for byte: in our 1080p recordings 41 % fewer instructions in the encoder while typing, 29 % on text, 16 % while dragging a window, about the same on full-screen scrolling and games
- At the default preset, `ultrafast`, the x264 builds no longer code still parts of the screen again after each swing of the quality setting, only when that makes them sharper: in our 1080p recordings 26 % fewer encoder instructions while typing, 29 % on text, 13 to 17 % while dragging a window and 10 % on menus, at the same picture quality and the same size or slightly smaller
- After a small change the x264 builds at the default preset, `ultrafast`, no longer go over the whole screen again to sharpen it, only over the parts that can still get sharper: for single changes in our 1080p recordings 46 % fewer encoder instructions on typing, 39 % on text and 22 % on menus, and 19, 10 and 1 % fewer bytes. Our menu recording settles 0.1 dB lower on average, at about 61 dB
- `--x264-stored-screens` (off by default, experimental) lets the x264 builds keep up to three earlier pictures and predict from them when the screen returns to one: 72 % fewer bytes on our alt-tab recording and 43 % fewer on menus, with at most 0.6 % more encoder instructions on the others. Safari, Firefox and hardware decoders aren't tested with it yet
- Linux x264 builds move from x264 r3108 to r3222 and no longer need `libx264-164`
- The x264 builds encode with two threads instead of one on machines with 4 to 7 CPUs, so 1440p video and games keep up with 60 fps better: in our recordings on a 4 vCPU Linux VM with a browser running, late or skipped pictures fell from 147 to 7 of 150 in the game and from 14 to 6 in the video. Typing and text take the same CPU instructions but up to about 40 % more encoder CPU time (typing at 1080p). `--encoder-threads 1` brings back one thread
- libaom and the x264 builds that apply starfold's patches are now told how far text has scrolled, measured from the picture, so scrolling a page takes fewer bytes at the same quality: 15 to 37 % fewer in AV1 and 28 to 50 % fewer in H.264 in our recordings of pages at 1080p and 1440p. Where nothing scrolls the bytes stay level, and looking for a scroll costs 0.4 to 2.4 % more encoder instructions, at most about 0.2 ms per picture at 1080p. A terminal log takes 10 % fewer bytes in H.264 for 6 % more instructions
- We backported seven upstream commits to libaom v3.15.3. In our 1080p tests with two threads, it encoded AV1 key pictures (the first picture for a new viewer or after a resize or reconnect) 1.3 to 1.8 times as fast as it did without those backports
- libaom moves from release v3.15.3 with ten patches to upstream libaom main at d55148739f (21 Dec 2026, not yet in a release), with only starfold's own patches. The same AV1 encode takes 9 to 22 % fewer CPU instructions on 15 of our 16 recordings and 16 % fewer on the terminal one (scroll hints off; 1, 2 and 4 threads; 1080p and 1440p; 4 vCPU Linux VM), for the same or slightly fewer bytes at equal quality. With scroll hints on, the scrolling recordings gain about 1 %. On 2 vCPU the first picture for a new viewer comes about 50 ms sooner at the median (10 to 108 ms). One new upstream speed feature for small coloured details stays off: on the terminal recording it would cost 19 to 32 % more instructions; its colour quality stays as before (+0.04 dB). Releases will move to the next libaom release once there is one.
- With libaom AV1, a new viewer of a screen that is partly photos or video (a tenth to half of it) gets the first picture in about half the time: in our recordings 0.6 to 1.0 s instead of 1.3 to 2.4 s at 1 Mbit/s and 1080p, a web page with photos 1.0 s instead of 1.4 s. Text, full-screen games and screens above 2560x1440 are coded as before, and so is 1440p below about 1.8 Mbit/s
- The page, its scripts and `dav1d.wasm` are sent gzipped to browsers that take it (all do). The first visit downloads 28 kB instead of 143, and the first picture comes sooner on slow links. The font (68 kB) is only fetched when the files panel or the drop area is opened. A proxy that edits the page has to ask for it uncompressed (nginx: `proxy_set_header Accept-Encoding "";`)
- On a repeated visit the browser only asks whether the page and its files have changed, instead of downloading them again. After an upgrade of the server it gets the changed files on the next load, as before
- The page names its two main scripts by their content, and the browser keeps them: a repeated visit does not even ask whether these two have changed, and after an upgrade the page names the new ones. On a first visit Chrome and Firefox fetch both at once instead of one after the other. At 40 ms round trip time the first picture comes 50 to 85 ms sooner on a repeated visit. Behind a proxy that cuts query strings off, the browser still asks for them on every visit
- With libaom AV1, a still screen gets sharp sooner after a key picture, such as the one a new viewer gets. Sharpening now continues from the key's own quality. Before, it first sent up to 23 updates with next to nothing in them. In our recordings at 8 Mbit/s the picture is final 0.27 s after the key instead of 0.6 s at 1080p, and 0.37 s instead of 1.03 s at 1440p (without the time to encode and send), and the encoder needs 45 and 59 % fewer instructions for it
- When nobody else is watching or recording, a new viewer's first picture leaves the server together with the choice of codec, one round trip earlier. In our tests over a WebSocket the desktop showed about 40 ms sooner on a link with 40 ms round trips and about 100 ms sooner with 100 ms
- On a slow link a still screen gets sharp sooner. With libaom, and at the default preset with the x264 builds that apply starfold's patches, a sharpening pass too large for the link now covers part of the screen, starting around the last change. Before, it went out coarser for the whole screen, waited until the screen had been still for 2 s, or never came. In our 1080p and 1440p recordings (median, without the time to encode) a new viewer has a sharp picture, 50 dB, after 0.5 instead of 2.5 s with AV1 at 1 Mbit/s and 0.3 instead of 2.4 s at 2 Mbit/s, and with x264 after 1.7 instead of 1.9 s at 2 Mbit/s. At 4K and 2 Mbit/s AV1 used to stay soft for good on five of our six recordings
- With libaom AV1, what you type, click or scroll shows on a slow link with less delay, and a page you turn is sharp sooner. While input goes on, and for 2 s after, starfold sharpens the picture only part of the way, and the picture that answers carries only what changed. In live sessions on a 1080p page of text, nine of ten answers arrived within 68 instead of 111 ms at 1 Mbit/s and within 67 instead of 79 ms at 2 Mbit/s, and a turned page reached 50 dB after 1.0 instead of 3.3 s and after 0.7 instead of 3.6 s, with fewer bytes
- Sharpening passes wait 0.1 s after a key press, a click or a turn of the wheel, so that the program's answer has the link to itself. Input that goes on without a break holds them back for a second at most
- With starfold's patched x264 at the default preset and with a bitrate cap (the default), text stays sharp while you type without a pause on a slow link. Answers to what you type leave the sharpening of the rest of the screen to small passes between the keys. In live sessions, a minute of typing on a 1080p page of text, the page reached 50 dB after 17 instead of 64 s at 1 Mbit/s and after 16 instead of 63 s at 2 Mbit/s, while 99 of 100 keys showed within 212 ms as before, and within 136 instead of 138 ms
- On a slow link, up to about 3 Mbit/s, a moving picture shows more pictures a second (with x264 at 1 Mbit/s 23 instead of 17), and what happens next to it waits less. Once pictures have been late for a second, the target bitrate can now go down to 1500 kbit/s (`--min-kbps`, before 2000). The picture is a little coarser while it moves, and with x264 at 1 Mbit/s and less, text next to it takes longer to get fully readable. A viewer whose device is slow to show pictures gets the lower bitrate too. Two seconds after the last late picture the target goes back to 2000, or it rises step by step if the picture still moves and uses it. This also holds for a `--min-kbps` below 2000 that you set yourself, and sharpening a still screen may then use a tenth of 2000 kbit/s
- A `--min-kbps` above `--max-kbps` no longer lets the target bitrate go over the cap: the cap wins, with a warning at the start
- With `--min-kbps 0`, the target bitrate for a very slow viewer can no longer fall to 0, which encoders take for no cap at all. With a `--min-kbps` above 8000, a stream starts at that bitrate. Before, it started at 8000, and the first late picture raised it
- With starfold's patched x264 at the default preset and with a bitrate cap (the default), someone who turns one page after another can read them. A page that comes out too coarse to read is made readable right away, in small steps, each planned to take the link for 40 ms or less; only the last steps of sharpness still wait until the page has stood still for longer. Before, all of it waited, up to 2.4 s, and many pages were turned before it began. In live sessions at 8 Mbit/s with a page turn every 1.2 to 3 s, every page of ordinary text was readable when the next one came, instead of 38 in 100. That costs bandwidth: 87 instead of 36 kB/s there, and up to 199 instead of 27 on pages packed with text at 2 Mbit/s. Scrolling ordinary text takes about a quarter more bytes, and the text is sharper for it while it moves: 39 instead of 32 dB at 10 Mbit/s. An answer to a key also no longer carries sharpening for the rest of the screen: half of the keys showed within 63 ms instead of 74, and at 0.5 Mbit/s within 78 instead of 140
- With starfold's patched x264 at the default preset and with a bitrate cap (the default), typing costs less. The server now goes by how sharp a change already came out instead of sharpening each one again. In our 1080p recording at 10 Mbit/s that is 23 % fewer bytes and 41 % fewer instructions in the server than before this change, and the text is as sharp
- On X11, a change that a program draws in pieces, such as a title bar and then the page below it, now reaches the viewer in one picture. Before, the capture often began after the first piece, and the rest followed in a second picture about 15 ms later. In our 1080p recordings on a LAN with two server CPUs (median, until the whole change shows), text takes 11 instead of 23 ms, a window switch 18 instead of 33 ms and dragging a window 9 instead of 24 ms with x264, and 9 instead of 24, 13 instead of 28 and 11 instead of 26 ms with AV1. A window switch in x264 takes 38 % fewer bytes. Its first sign comes 2 to 5 ms later, and with x264 it is coarser until it is sharpened. On a 2 Mbit/s link half of the x264 window switches show within 94 instead of 150 ms, but the slowest take longer than before

### Changes

- On Linux, starfold connects to a local X display only through its socket file `/tmp/.X11-unix/X<N>`, no longer the abstract socket (x11rb 0.14). An X server that can't write to `/tmp/.X11-unix`, for example in a container where that directory belongs to root with mode 755, listens on the abstract socket only. starfold then stops at start, says so and names the fix: mode 1777 on `/tmp/.X11-unix`, then restart the X server
- The Python client's `pillow` extra asks for Pillow 13 or newer, which fixes a series of security advisories. Python 3.10 gets 12.3 or newer, without those fixes, because Pillow 13 needs Python 3.11
- `Screenshot.image()` in the Python client opens PNG only, the format the server sends. Before, Pillow would have opened any image format it knows

## 0.5.0

Video and audio travel on QUIC by default, beside the WebSocket: the server also listens on a UDP port (see below for moving it or turning it off). The browser client gains a 1:1 view and sharp pixels at exactly 2x, and the libaom encoder predicts from the picture you just left. It also fixes wrong pixels at the picture's edges from AV1 with two or more encoder threads, which 0.3.2, 0.4.0 and 0.4.1 have.

### Features

- With libaom AV1, returning to a window that changed while it was covered is mostly sharp at once instead of after about 0.5 s, because the encoder also predicts from the picture just left. Recordings with a switch every 2 to 10 s took 15 % fewer bytes in total, single runs up to 12 % more; windows that did not change are mostly coded as before
- Video and audio on QUIC are on by default: the server listens on the UDP port with its TCP listener's address and number, `--listen-quic HOST:PORT` moves it and `--listen-quic=false` turns it off; a UDP port that can't be had leaves the media on the WebSocket, and the port answers a first packet with a Retry only
- The browser client takes its video and audio on QUIC through WebTransport when its WebTransport can pin a certificate hash (Chrome and Edge 100+, Firefox 125+, Safari 26.4+) and the page is in a secure context; after any error, or 1.5 s without a session, the media stays on the WebSocket for that socket. The page's stats say which transport it ended on
- A desktop enlarged to exactly twice its size in device pixels, by the pixel ratio the browser reports, is shown with sharp pixels instead of smoothed ones
- The browser client's 1:1 view shows one desktop pixel on one device pixel. Use the toolbar button, `?view=1:1`, or `view` and `setView()` in an embed. The scroll bars, or the wheel with Alt (Option) held, move the view. The plain wheel, touch gestures and keys go to the desktop
- The browser client asks for video as soon as it knows which codecs it can decode, without first measuring the display's refresh rate, which follows in a message of its own: the first picture after a page load comes about 0.3 to 0.45 s sooner
- On Linux, `GET /screenshot` answers from the last PNG until the X server reports a change, instead of making a new one on every call, and carries an `ETag`: `If-None-Match` gets a 304. With `STARFOLD_DIRECT_FB=1` in use, or when the X server refuses to watch the screen with XDamage, every call makes a new one as before, as on macOS and Windows

### Fixes

- AV1 from libaom with two or more encoder threads (what the server streams with by default) could leave wrong pixels at the picture's edges after a keyframe that used intra block copy; later frames built on them until the next keyframe, after which it could happen again. starfold now builds libaom with a one-line fix, `crates/starfold-aom-sys/patches/0001-intrabc-reference-borders.patch`

## 0.4.1

### Breaking: the Python package's dependencies

- From 0.4.1, `starfold-server` on PyPI depends on nothing; up to 0.4.0 it installed the client. `pip install starfold-server` installs the binary and the `starfold` command alone. The command imports only Python's standard library, then on Linux and macOS replaces its process with the binary, and on Windows runs the binary as a child process and exits with its status. The client (`starfold` at the same version, and httpx) is the `client` extra: `pip install "starfold-server[client]"`. Without it, `start_server()`, `LocalServer.client()` and `LocalServer.async_client()` raise an `ImportError` that names the extra, and `import starfold` raises `ModuleNotFoundError`. `binary_path()`, `check_libraries()` and their errors work without it (the errors are `starfold.StarfoldError`s when the client is installed, plain `Exception`s otherwise)

Nothing else changed.

## 0.4.0

The client and the server are separate packages on npm and PyPI. `starfold` is the client alone,
with no binary and no `starfold` command; the server, its command and starting one from code are
`@starfold/server` on npm and `starfold-server` on PyPI, which depend on the client at the same
version. Staying on 0.3.2 changes nothing: starfold 0.3.2 on npm and on PyPI still carries the server. The crate on crates.io is still `starfold`, the server.

| 0.3.2                                                                                                                                                                                                                                                                      | 0.4.0                                                                              |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `import { startServer } from 'starfold'`, and likewise `LocalServer`, `StartServerOptions`, `binaryPath`, `checkLibraries`, `missingLibraries`, `platformKey`, `serverPackage`, `LINUX_LIBRARIES_HINT`, `BinaryNotFoundError`, `MissingLibrariesError`, `ServerStartError` | the same names from `'@starfold/server'`                                           |
| `npx starfold` / `npm i -g starfold` (the command)                                                                                                                                                                                                                         | `npx @starfold/server` / `npm i -g @starfold/server`                               |
| `from starfold import start_server`, and likewise `LocalServer`, `binary_path`, `check_libraries`, `BinaryNotFoundError`, `MissingLibrariesError`, `ServerStartError`                                                                                                      | the same names from `starfold_server`                                              |
| `pip install starfold` (for the command or `start_server`)                                                                                                                                                                                                                 | `pip install starfold-server`                                                      |
| `pip install "starfold[pillow]"` with the server                                                                                                                                                                                                                           | `pip install starfold-server "starfold[pillow]"`                                   |
| `uvx starfold` / `pipx run starfold`                                                                                                                                                                                                                                       | `uvx --from starfold-server starfold` / `pipx run --spec starfold-server starfold` |
| the client: `Starfold`, `AsyncStarfold`, `act`, `StarfoldError` and the client's other errors, the types                                                                                                                                                                   | unchanged                                                                          |
| `cargo install starfold`                                                                                                                                                                                                                                                   | unchanged                                                                          |

`starfold-server` is on PyPI for the four platforms with a release binary (Linux x86_64 and aarch64
with glibc 2.39+, macOS arm64, Windows x86_64). Elsewhere (musl, an older glibc, Intel macOS,
Windows on Arm) `pip install starfold-server` finds no distribution: install its pure wheel,
`starfold_server-0.4.0-py3-none-any.whl` from the GitHub release, and set `STARFOLD_BIN` to a
starfold binary, or use the client against a server running elsewhere. On npm, `@starfold/server`
installs there without a binary and takes `STARFOLD_BIN` likewise.

### npm

- `starfold` is the TypeScript client only: no dependencies, no `bin`, no optional dependencies; its exports are `Starfold`, `act`, the errors and the types. `startServer` and the rest of the server's API are not in it, with no stand-ins (a named import of one fails at link time and in `tsc`)
- New `@starfold/server`: the `starfold` command and `startServer`, `LocalServer` (whose `client()` is the `starfold` package's `Starfold`), `StartServerOptions`, `binaryPath`, `checkLibraries`, `missingLibraries`, `platformKey`, `serverPackage`, `LINUX_LIBRARIES_HINT`, `BinaryNotFoundError`, `MissingLibrariesError` and `ServerStartError` (still `StarfoldError`s, the client's), unchanged in behaviour; `STARFOLD_BIN` still works. It depends on `starfold` at exactly its own version and installs the binary from `@starfold/server-<platform>`, now its optional dependencies
- The four `@starfold/server-<platform>` packages are unchanged but for the version, and `@starfold/web` likewise

### PyPI

- `starfold` is the Python client alone: `Starfold`, `AsyncStarfold`, `act` and the errors, an
  sdist and a pure wheel, no binary and no `starfold` command.
- `starfold-server` (new, import `starfold_server`) is the server: the `starfold` command,
  `start_server()`, `LocalServer`, `binary_path()`, `check_libraries()`, `BinaryNotFoundError`,
  `MissingLibrariesError` and `ServerStartError` (still `starfold.StarfoldError`s), unchanged in
  behaviour; `LocalServer.client()` returns a `starfold.Starfold`. It requires exactly
  `starfold==0.4.0` and comes as four platform wheels (Linux x86_64 and aarch64, macOS arm64,
  Windows x86_64), each with that platform's binary; `STARFOLD_BIN` still names another one.
- `from starfold import start_server` (or any other moved name) raises an `ImportError` that
  names `starfold-server` and the new import.

## 0.3.2

The first release of kyora starfold. Prebuilt binaries for Linux (x86_64, aarch64), macOS (Apple
silicon) and Windows (x86_64) are attached to each release, each as a default build with libaom
distributed under MIT and a GPL-2.0-or-later build with x264; see [Install](README.md#install).

### Changes

- The default encoder is AV1 from libaom, built from source and linked statically; the default build is distributed under MIT. On a host with a hardware H.264 encoder that isn't experimental, the default stays that encoder. Viewers need a protocol 2 client: WebCodecs decodes AV1 in current Chrome, Edge and Firefox, and in Safari where the device decodes AV1; elsewhere the web client decodes it with dav1d-wasm on the CPU, which on 4 vCPUs holds 30 fps up to 1600x900 and about 26 fps at 1080p in Chromium (#94)
- x264 is an optional feature, `--features x264` (needs the x264 library, e.g. `libx264-dev`); a build with it is GPL-2.0-or-later. Where there is no hardware H.264 encoder its base stream (recordings, protocol 1, viewers without AV1) is H.264 from x264 and browsers that decode AV1 get AV1 from libaom; with `--encoder x264` every viewer gets x264 (#94)
- A build without an H.264 encoder closes a protocol 1 viewer with close code 4406 and a reason; build with x264, or use hardware H.264, to keep protocol 1 viewers (#94)
- libaom picks its own thread count unless `--encoder-threads` is given: 4 up to 1080p, 8 above, at most the CPUs, but never under 2 per encoder (so 2 on a 1-CPU host). 4K at 30 fps needs 8 or more CPUs; on fewer the server sends fewer frames, dropping captures instead of queueing them (#94)
- Recordings of an AV1 stream are AV1 in MP4: they play in current Chrome, Edge and Firefox, VLC, mpv and ffmpeg, and in Safari and QuickTime only on Apple devices with AV1 hardware decode (#94)
- A lower frame rate no longer makes libaom's picture blurrier: each frame is budgeted for the new frame rate (#94)

### Features

- `POST /input` for keyboard and mouse input, and the Python SDK (#2)
- Encoder capability registry with startup probes, and VideoToolbox H.264 and HEVC on macOS (#5)
- Codec negotiation between server and browser, encoder cohorts and switching codec mid-session (#6)
- `--encoder auto`: a hardware encoder by default where the host has one that isn't experimental (VideoToolbox); the experimental VA-API, NVENC, Media Foundation and Quick Sync encoders stream only when pinned with `--encoder`, and `--experimental-hw-probes` opens them at startup to probe them (#7)
- Decoding in a web worker, with a dav1d (WebAssembly) fallback for AV1 (#8)
- Recordings as MP4 segments that survive encoder changes (#9)
- A server warning when a recording response drops segments (#10)
- Refinement state kept per encoder cohort (#12)
- Benchmark harness against noVNC, with the November 2026 results (#13)
- Benchmark key-delivery check, and a count of the keys not painted as a frame of their own (#17)
- Software encoder arms for the benchmark: libvpx, libaom, SVT-AV1, Kvazaar and x265 (#16)
- Encoder frame budget at the frame rate actually taken, and the full rate while typing (#20)
- Hardware encoder probes run in child processes, so a crashing driver can't take the server down (#21)
- Experimental VA-API H.264, HEVC and AV1 encoders (#23)
- Opt-in 120 fps with hardware VideoToolbox (`--high-fps`, server side) (#22)
- Experimental NVENC H.264, HEVC and AV1 encoders (#25)
- Display rate, a time-based decoder queue and slow-viewer handling for `--high-fps` (#24)
- Experimental Media Foundation H.264, HEVC and AV1 encoders on Windows (#26)
- File endpoints hardened, with an explicit `--files-root`: on Linux and macOS paths resolve beneath the root by file descriptor; Windows checks a path and then opens it by name (#35)
- New names for the flags and environment variables inherited from upstream, with the old ones as deprecated aliases (#38)
- macOS: a flag to show the host cursor in the video (#47)
- Touch: a double tap double-clicks on the same spot (#50)
- x264 is the software H.264 encoder (#3, #36)
- x264 refines a frozen picture by QP (#41)
- Intel Quick Sync on Windows, in a helper process the server can kill (experimental) (#56)
- The Quick Sync helper logs the mode it opens its session with (#61)
- Embeddable web client: `mount()` with a per-connect preamble (#77)
- Recording is off by default (`--enable-recording`), with owner-only recording ids; `--read-only` is decided in one place (#79)
- The embeddable client works end to end over an exec-style byte bridge (#80)
- A unix socket listener, `--listen-unix` (Linux), and a framed WebSocket mode, `--framed` (#85)
- `starfold attach DIR`: a per-connection relay to the unix socket listener (Linux) (#88)
- A recording of an AV1 encode is AV1 in MP4 (`av01`), not only H.264; a codec change mid-recording starts a new segment, and a frame no MP4 sample can be made of ends it with `bad_frame` (#93)

### Fixes

- Shifted main-row keys no longer land on the keypad with the Mac key map (#4)
- Stalled viewers are detected by acknowledgement silence, not frame age (#14)
- Refinement converges on a still picture (#15)
- Refinement works through the padding wrapper for odd capture sizes (#18)
- Refinement ladder passes stay at the 200 ms size; only tail passes grow (#19)
- Web client reuses its canvas 2D context instead of requesting it again (#46)
- Windows loads the system DLLs the encoders open (NVENC, CUDA, Media Foundation) from System32, not from the executable's or the current directory (#54)
- VA-API encoding works on AMD radeonsi (#55)
- No filler data in VA-API constant-bitrate streams (#57)
- Quick Sync gives up through one path on every missed deadline (#58)
- VA-API takes the full encode entrypoint when the driver also offers low-power (#59)
- Quick Sync opens the full encoder first and LowPower only if that is refused (#60)
- `/stats` no longer lists a backend that is off as chosen (#64)
- An encoder that holds its bitrate cap gets exactly its share of the area (#65)
- A viewer that connects during a resize ends on the newest hello (#67)
- Hellos no longer offer a backend that is off (#66)
- A paint-over doubles the bitrate cap only on an encoder that doesn't hold it (#70)
- The embeddable client signals when there is no common codec, ends the session on a worker error and keeps the host page's focus (#81)
- A paste in the embeddable client that a blur drops sends nothing; unmounting after a worker error still reports a close (#83)
- Capture reads an Xvfb `-shmem` framebuffer directly only when `STARFOLD_DIRECT_FB=1` asks for it, and only its own X server's (#82)

### Documentation, benchmarks and CI

- Monorepo layout, fork attribution, CI and the upstream sync (#1)
- An A/A arm by default in the sets of the starfold-vs-noVNC benchmark (#27)
- Tests change the system's FUSE settings only when `STARFOLD_TEST_SYSTEM_FUSE=1` asks for it (#87)
- vcpkg download cache and bounded retries in the Windows cross-check (#30)
- Benchmark results refreshed against main (#29)
- Steal share in the benchmark's quality rows (#31)
- The README, logo, social card and licensing notes (#34)
- Neutral provenance comments and results wording (#39)
- A File transfer section and the supported-versions note (#40)
- Package installs in CI fail fast with a timeout and retry once (#42)
- A blocked upstream sync ends green with a warning (#43)
- An upstream skip list with skipped and held commits (#44)
- One upstream commit per sync run (#45)
- Synced commit messages without upstream's HTML, and the sync status by kind (#49)
- Upstream sync bookkeeping (#51, #52)
- Test fakes for the Quick Sync helper read their Open request before replying (#62)
- A CI job for the SVT-AV1 and x265 benchmark arms (#68)
- VA-API docs say when low-power is taken (#69)
