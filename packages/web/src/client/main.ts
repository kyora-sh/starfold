// Main thread: layout, input capture, cursor, clipboard, files, microphone and audio.
// Video decode/paint and the socket live in the worker (worker.ts).
import { aliasVoxlStats } from '../compat';
import { displayHz } from '../pace';
import { cmd } from '../protocol';
import type { FromWorker, ToWorker } from '../protocol';
import type { App } from './app';
import { blocksInput, el } from './app';
import { createAudio } from './audio';
import { createClipboard } from './clipboard';
import { createCursor } from './cursor';
import { createFiles } from './files';
import { setupKeyboard } from './keyboard';
import { createMic } from './mic';
import { setupPointer } from './pointer';
import { createResize } from './resize';
import { setupToolbar } from './toolbar';
import { createVideo } from './video';
import { onDprChange } from './view';

/**
 * how long audio waits for the first picture; it starts without one after that (a hidden tab,
 * no codec in common). making its context can hold the page's thread for 100 ms, and the worker
 * doesn't start meanwhile.
 */
const AUDIO_WAIT_MS = 2000;

function main() {
	const canvas = el<HTMLCanvasElement>('screen');
	const statusEl = el('status');
	const statsEl = el('stats');
	const params = new URLSearchParams(location.search);
	window.fps = 0;
	window.starfoldStats = {};
	aliasVoxlStats(window);

	// Browsers only offer WebCodecs on HTTPS pages and localhost, so a page opened over
	// plain HTTP from another machine can't decode the stream whatever the browser.
	if (!window.isSecureContext) {
		statusEl.textContent =
			'starfold needs HTTPS or localhost: browsers only decode video on secure pages. Serve it over HTTPS, or forward the port and open localhost.';
		return;
	}
	// Which codecs decode is the worker's to find out; it needs OffscreenCanvas.
	if (!canvas.transferControlToOffscreen) {
		statusEl.textContent = 'This browser lacks OffscreenCanvas support.';
		return;
	}

	const wsUrl = new URL('ws', location.href);
	wsUrl.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
	wsUrl.search = location.search;
	const named = document.getElementById('worker') as HTMLLinkElement | null;
	const worker = new Worker(
		(named?.href ?? 'worker.js') + '#' + location.search
	);
	const post = (m: ToWorker, transfer: Transferable[] = []) =>
		worker.postMessage(m, transfer);
	// The display's refresh rate, for the hello: the server sends no faster than it shows.
	const stamps: number[] = [];
	const tick = (t: number) => {
		stamps.push(t);
		if (t - stamps[0] < 500) return requestAnimationFrame(tick);
		const hz = displayHz(stamps);
		if (hz) post({ t: 'hz', hz });
	};
	requestAnimationFrame(tick);
	const app: App = {
		worker,
		post,
		send: (d) => {
			if (!blocksInput(app, d)) post({ t: 'send', d });
		},
		sendBin: (type, bytes) => {
			// The server drops every binary message from read-only viewers.
			if (app.readOnly) return;
			const msg = new Uint8Array(bytes.byteLength + 1);
			msg[0] = type;
			msg.set(bytes, 1);
			post({ t: 'sendBin', d: msg.buffer }, [msg.buffer]);
		},
		surface: el('surface'),
		kbd: el<HTMLTextAreaElement>('kbd'),
		tools: el('tools'),
		isMac: /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent),
		remoteMac: false,
		readOnly: false,
		inIframe: window !== window.top,
		desk: { w: 0, h: 0 },
		view: { mode: params.get('view') === '1:1' ? '1:1' : 'fit', scale: 1 },
	};

	const cursor = createCursor(app);
	// ?present=canvas: the worker paints every frame onto the canvas instead.
	const useVideo =
		params.get('present') !== 'canvas' &&
		typeof MediaStreamTrackGenerator !== 'undefined';
	/** opening audio holds the page's thread, so the browser draws the first picture before it. */
	const startAudio = () => {
		clearTimeout(audioTimer);
		setTimeout(audio.start);
	};
	let firstFrame = false;
	const onFirstPaint = () => {
		if (firstFrame) return;
		firstFrame = true;
		window.starfoldFirstFrame = performance.now();
		window.dispatchEvent(new Event('starfold:firstframe'));
		requestAnimationFrame(startAudio);
	};
	const video = createVideo(app, canvas, useVideo, cursor.apply, onFirstPaint);
	const clipboard = createClipboard(app);
	const audio = createAudio(app);
	// Autoplay may be allowed (iframe allow="autoplay"), so it is tried without a gesture too.
	const audioTimer = setTimeout(audio.start, AUDIO_WAIT_MS);
	// Browsers only allow audio and clipboard writes after a user gesture.
	const onInteract = () => {
		audio.start();
		clipboard.flush();
	};
	setupPointer(app, onInteract);
	setupKeyboard(app, clipboard, onInteract);
	setupToolbar(app, video.layout, video.setMode);
	onDprChange(video.layout);
	const files = createFiles(app);
	const mic = createMic(app);
	const resize = createResize(app);

	const offscreen = canvas.transferControlToOffscreen();
	post(
		{
			t: 'init',
			canvas: offscreen,
			url: wsUrl.href,
			presentToMain: useVideo,
			// ?framed=1: the server runs with --framed, behind a hop that carries binary only.
			framed: params.get('framed') === '1',
		},
		[offscreen]
	);

	// Stop video when nobody can see it.
	let videoOn: boolean | null = null;
	function updateVisibility(force = false) {
		const on =
			!document.hidden && window.innerWidth > 0 && window.innerHeight > 0;
		if (on !== videoOn || force) {
			videoOn = on;
			post({ t: 'video', on });
		}
	}
	document.addEventListener('visibilitychange', () => {
		updateVisibility();
		if (document.hidden) app.send(cmd.releaseAll);
	});
	window.addEventListener('resize', () => {
		video.layout();
		updateVisibility();
	});
	updateVisibility();

	worker.addEventListener('message', (e: MessageEvent<FromWorker>) => {
		const m = e.data;
		switch (m.t) {
			case 'frames':
				video.present(m.parts);
				break;
			case 'surface':
				video.setSurface(m.s);
				break;
			case 'painted':
				requestAnimationFrame(onFirstPaint);
				break;
			case 'hello':
				app.desk.w = m.w;
				app.desk.h = m.h;
				app.remoteMac = m.os === 'macos';
				app.readOnly = !!m.readOnly;
				app.tools.classList.toggle('read-only', app.readOnly);
				video.build(m.stripes && m.stripes.length ? m.stripes : [[0, m.h]]);
				video.layout();
				files.setup(m.files);
				mic.setup(!!m.mic && !app.readOnly);
				resize.setup(m.resize, m.conn);
				statusEl.style.display = 'none';
				break;
			case 'codec':
				// Protocol 2: this epoch's size, or that nothing the server sends decodes here.
				if (m.error === undefined) {
					app.desk.w = m.w;
					app.desk.h = m.h;
					video.build(m.stripes.map((s): [number, number] => [s.y, s.h]));
					video.layout();
					statusEl.style.display = 'none';
				} else {
					statusEl.style.display = '';
					statusEl.textContent = `This browser decodes none of the server's video codecs (${m.error}).`;
				}
				break;
			case 'status':
				if (m.s === 'closed') {
					resize.setup(undefined);
					mic.stop();
					statusEl.style.display = '';
					statusEl.textContent = 'Reconnecting…';
				}
				if (m.s === 'open') updateVisibility(true);
				break;
			case 'cursor':
				cursor.set(m.buf);
				break;
			case 'clip':
				clipboard.onRemoteText(m.d);
				break;
			case 'clipImage':
				clipboard.onRemoteImage(m.buf);
				break;
			case 'mic':
				if (!m.on) mic.stop();
				break;
			case 'stats':
				window.fps = Math.round(m.fps);
				window.starfoldStats = m;
				if (params.has('stats')) {
					statsEl.style.display = 'block';
					statsEl.textContent = [
						`${m.fps.toFixed(1)} fps  ${(m.kbps / 1000).toFixed(2)} Mbps`,
						`decode p50 ${m.decodeP50.toFixed(1)} p95 ${m.decodeP95.toFixed(1)} ms  server ${m.pipeMs.toFixed(1)} ms`,
						`${m.codec || ''} ${m.implementation || ''}${m.hw ? ` (${m.hw})` : ''}`,
						`${m.encoder || ''}`,
						`dropped ${m.dropped}  q=${m.queue}`,
					].join('\n');
				}
				break;
			case 'log':
				console.warn('[starfold]', m.s);
				break;
		}
	});
}

main();
