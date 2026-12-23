// A viewer of a screen on which nothing changes, end to end: a starfold on its own Xvfb showing
// one colour, with the sharpening passes off, so the server sends exactly one picture. The page
// has to show it: on the first join, to a second viewer, painted onto the canvas instead of a
// <video>, after a codec switch and after a reconnect.
// Usage: node still.mjs   (XVFB, STARFOLD_BIN, STARFOLD_ENCODER, CHROMIUM, PLAYWRIGHT_NODE_MODULES)
import { createRequire } from 'module';
import { spawn, spawnSync } from 'child_process';
import fs from 'fs';
import path from 'path';
import { prepareXvfb } from './xvfb.mjs';
const require = createRequire(process.env.PLAYWRIGHT_NODE_MODULES || process.cwd() + '/node_modules/');
let pw;
try {
	pw = require('playwright');
} catch {
	pw = require('playwright-core');
}
const { chromium } = pw;

const HERE = new URL('.', import.meta.url).pathname;
const bin = process.env.STARFOLD_BIN || path.join(HERE, '../../target/release/starfold');
const DISPLAY = process.env.STILL_DISPLAY || ':12';
const port = process.env.STARFOLD_PORT || '6912';
const base = `http://127.0.0.1:${port}`;
const ORANGE = [255, 128, 0];
const BLUE = [0, 64, 255];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failed = 0;
const check = (ok, what) => {
	console.log(`${ok ? 'PASS' : 'FAIL'} ${what}`);
	if (!ok) failed++;
};
const until = async (f, ms = 5000) => {
	for (const t = Date.now(); Date.now() - t < ms; await sleep(50)) {
		const v = await f();
		if (v) return v;
	}
	return null;
};

const env = { ...process.env, DISPLAY, STARFOLD_TEST_HOOKS: '1', RUST_LOG: 'info' };
const group = (cmd, args, opts) => spawn(cmd, args, { detached: true, ...opts });
const kill = (g) => {
	try {
		process.kill(-g.pid, 'SIGKILL');
	} catch {}
};
const paint = (rgb) => spawnSync('xsetroot', ['-solid', `#${Buffer.from(rgb).toString('hex')}`], { env });
const out = fs.openSync('/tmp/starfold-still.log', 'w');
const serve = async () => {
	const args = [`--port=${port}`, '--audio-enabled=false', '--enable-basic-auth=false', '--paintover-burst=0'];
	if (process.env.STARFOLD_ENCODER) args.push(`--encoder=${process.env.STARFOLD_ENCODER}`);
	const s = group(bin, args, { env, stdio: ['ignore', out, out] });
	await until(() => fetch(`${base}/healthz`).then((r) => r.ok, () => false), 10000);
	return s;
};

/** Whether `on` shows `rgb`, and is another <video> than the one marked old. */
const shows = (p, rgb, on = 'video.stripe') =>
	p.evaluate(([want, on]) => {
		const el = document.querySelector(on);
		if (!el || el === window.old) return false;
		const x = new OffscreenCanvas(1, 1).getContext('2d');
		x.drawImage(el, 100, 100, 1, 1, 0, 0, 1, 1);
		const got = x.getImageData(0, 0, 1, 1).data;
		return want.every((v, i) => Math.abs(v - got[i]) < 40);
	}, [rgb, on]);
const markOld = (p) => p.evaluate(() => void (window.old = document.querySelector('video.stripe')));

prepareXvfb();
const x = group(process.env.XVFB || 'Xvfb', [DISPLAY, '-screen', '0', '1280x720x24', '-shmem', '-ac', '-noreset', '-nolisten', 'tcp'], { stdio: 'ignore' });
let b, server;
try {
	await sleep(1000);
	paint(ORANGE);
	server = await serve();
	b = await chromium.launch({ executablePath: process.env.CHROMIUM || 'chromium', args: ['--no-sandbox'] });
	const open = async (query, what, on) => {
		const p = await b.newPage({ viewport: { width: 1280, height: 720 } });
		await p.goto(`${base}/${query}`, { waitUntil: 'commit' });
		check(await until(() => shows(p, ORANGE, on)), what);
		return p;
	};
	const p = await open('', 'the first viewer sees the picture');
	const second = await open('', 'a second viewer sees it');
	const canvas = await open('?present=canvas', 'a viewer that paints the canvas sees it', '#screen');
	await second.close();
	await canvas.close();

	await markOld(p);
	await fetch(`${base}/debug/renegotiate`, { method: 'POST' });
	check(await until(() => shows(p, ORANGE)), 'it shows again after a codec switch');

	await markOld(p);
	kill(server);
	paint(BLUE);
	server = await serve();
	check(await until(() => shows(p, BLUE), 10000), 'the new picture shows after a reconnect');
} catch (e) {
	check(false, String(e));
} finally {
	await b?.close();
	if (server) kill(server);
	kill(x);
}
console.log(failed ? `${failed} failed` : 'all passed');
process.exit(failed ? 1 : 0);
