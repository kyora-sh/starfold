import { describe, expect, test } from 'bun:test';
import { InputPath, THIN_MS } from '../src/input';
import { cmd } from '../src/protocol';
import { until } from './server';

/** An input path, what it gave the WebSocket and what went out in datagrams. */
function path() {
	const ws: string[] = [];
	const datagrams: string[] = [];
	const input = new InputPath((s) => ws.push(s));
	return {
		ws,
		datagrams,
		input,
		open: () => input.open((s) => datagrams.push(s)),
	};
}

const of = (l: string[], kind: string) => l.filter((s) => s.startsWith(kind));

describe('the way of the input', () => {
	test('without a session everything goes on the WebSocket as it is', () => {
		const { ws, datagrams, input } = path();
		for (const d of [cmd.key(97, true), cmd.move(1, 2), cmd.button(1, true)])
			input.send(d);
		input.mark();
		input.ack('ack');
		expect(ws).toEqual(['k,97,1', 'm,1,2', 'b,1,1', 'ack']);
		expect(datagrams).toEqual([]);
	});

	test('with one, short input is numbered behind an empty message and copied', () => {
		const { ws, datagrams, input, open } = path();
		input.send(cmd.key(97, true));
		open();
		input.send(cmd.key(97, false));
		input.send(cmd.clipboard('a,b\nc'));
		input.send(cmd.key(98, true));
		input.send(cmd.resize(3, 4));
		input.ack('ack');
		expect(ws).toEqual([
			'k,97,1',
			'n,1,',
			'n,2,k,97,0',
			'n,3,c,a,b\nc',
			'n,4,k,98,1',
			'sz,3,4',
			'ack',
		]);
		expect(datagrams).toEqual(['n,2,k,97,0', 'n,2,k,97,0\nn,4,k,98,1', 'ack']);
		input.close();
	});

	test('a button, key or scroll step takes the last position with it', () => {
		const { ws, datagrams, input, open } = path();
		open();
		input.send(cmd.move(1, 1));
		input.send(cmd.move(2, 2));
		input.send(cmd.button(1, true));
		input.send(cmd.button(1, false));
		input.send(cmd.move(3, 3));
		input.send(cmd.key(97, true));
		input.send(cmd.move(4, 4));
		input.send('sp,0,40');
		input.send('sp,0,40');
		expect(ws).toEqual([
			'n,1,',
			'mv,1,1,1,1',
			'n,2,mv,1,2,2,2',
			'n,3,b,1,1',
			'n,4,b,1,0',
			'n,5,mv,4,3,3,3',
			'n,6,k,97,1',
			'n,7,mv,6,4,4,4',
			'n,8,sp,0,40',
			'n,9,sp,0,40',
		]);
		expect(datagrams[1]).toBe('mv,1,2,2,2');
		expect(datagrams[2]).toBe('n,2,mv,1,2,2,2\nn,3,b,1,1');
		expect(datagrams[5]).toContain('n,5,mv,4,3,3,3\nn,6,k,97,1');
		expect(datagrams[7]).toContain('n,7,mv,6,4,4,4\nn,8,sp,0,40');
		input.close();
	});

	test('the WebSocket gets few of many positions and acknowledgements, and the last', async () => {
		const { ws, datagrams, input, open } = path();
		open();
		const burst = (from: number) => {
			for (let i = from; i < from + 50; i++) {
				input.send(cmd.move(i, i));
				input.ack(`a${i}`);
			}
		};
		burst(1);
		expect(ws).toEqual(['n,1,', 'mv,1,1,1,1', 'a1']);
		expect(of(datagrams, 'a').length).toBe(50);
		expect(of(datagrams, 'mv,').length).toBe(50);
		await until(() => ws.includes('mv,1,50,50,50') && ws.includes('a50'));
		burst(51);
		await until(() => ws.includes('mv,1,100,100,100') && ws.includes('a100'));
		expect(ws.length).toBeLessThan(12);
		// at rest the last position goes out again twice
		const last = () => datagrams.filter((s) => s === 'mv,1,100,100,100');
		await until(() => last().length === 3);
		await Bun.sleep(THIN_MS);
		expect(last().length).toBe(3);
		input.close();
	});

	test('what waits for the WebSocket goes there when the session ends, not to the next socket', () => {
		const { ws, input, open } = path();
		open();
		for (const at of [1, 2]) input.send(cmd.move(at, at));
		for (const a of ['a1', 'a2']) input.ack(a);
		input.close();
		expect(ws).toEqual(['n,1,', 'mv,1,1,1,1', 'a1', 'mv,1,2,2,2', 'a2']);
		input.send(cmd.move(3, 3));
		input.ack('a3');
		expect(ws.slice(-2)).toEqual(['mv,1,3,3,3', 'a3']);
		open();
		for (const at of [4, 5]) input.send(cmd.move(at, at));
		const before = ws.length;
		input.reset();
		expect(ws.length).toBe(before);
	});

	test('a copy goes out four times in all, and never after the session', async () => {
		const { ws, datagrams, input, open } = path();
		open();
		input.send(cmd.key(97, true));
		await until(() => datagrams.length === 4);
		await Bun.sleep(100);
		expect(datagrams).toEqual(Array(4).fill('n,2,k,97,1'));
		input.send(cmd.key(97, false));
		input.close();
		input.send(cmd.key(98, true));
		await Bun.sleep(50);
		expect(datagrams.length).toBe(5);
		expect(ws.at(-1)).toBe('n,4,k,98,1');
		open();
		input.send(cmd.key(98, false));
		expect(ws.at(-1)).toBe('n,5,k,98,0');
		input.reset();
		input.send(cmd.key(99, true));
		expect(ws.at(-1)).toBe('k,99,1');
	});
});
