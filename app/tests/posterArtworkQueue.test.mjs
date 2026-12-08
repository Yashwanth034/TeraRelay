import assert from 'node:assert/strict';
import test from 'node:test';

import { PosterArtworkQueue } from '../src/posterArtworkQueue.ts';

function deferred() {
    let resolve;
    const promise = new Promise((res) => { resolve = res; });
    return { promise, resolve };
}

test('poster artwork requests are deduplicated and cached', async () => {
    const queue = new PosterArtworkQueue();
    let calls = 0;
    const loader = async () => {
        calls += 1;
        return 'data:image/jpeg;base64,AAAA';
    };

    const [first, second] = await Promise.all([
        queue.get('poster-1', loader),
        queue.get('poster-1', loader),
    ]);

    assert.equal(first, second);
    assert.equal(calls, 1);
    assert.equal(await queue.get('poster-1', loader), first);
    assert.equal(calls, 1);
});

test('empty artwork results are not cached and can be retried', async () => {
    const queue = new PosterArtworkQueue();
    let calls = 0;
    const loader = async () => (++calls === 1 ? '' : 'data:image/jpeg;base64,AAAA');

    assert.equal(await queue.get('poster-2', loader), '');
    assert.equal(await queue.get('poster-2', loader), 'data:image/jpeg;base64,AAAA');
    assert.equal(calls, 2);
});

test('poster requests respect the concurrency limit', async () => {
    const queue = new PosterArtworkQueue(2);
    const gates = Array.from({ length: 5 }, () => deferred());
    let active = 0;
    let maxActive = 0;
    let started = 0;

    const requests = gates.map((gate, index) => queue.get(`poster-${index}`, async () => {
        active += 1;
        started += 1;
        maxActive = Math.max(maxActive, active);
        await gate.promise;
        active -= 1;
        return `image-${index}`;
    }));

    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(started, 2);
    assert.equal(maxActive, 2);

    gates[0].resolve();
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(started, 3);

    for (const gate of gates.slice(1)) gate.resolve();
    assert.deepEqual(await Promise.all(requests), gates.map((_, index) => `image-${index}`));
    assert.equal(maxActive, 2);
});

test('invalidating artwork prevents an older request from repopulating the cache', async () => {
    const queue = new PosterArtworkQueue();
    const gate = deferred();
    const oldRequest = queue.get('poster-3', () => gate.promise);

    queue.invalidate('poster-3');
    gate.resolve('stale-image');
    assert.equal(await oldRequest, 'stale-image');
    assert.equal(queue.getStats().cachedEntries, 0);

    assert.equal(await queue.get('poster-3', async () => 'fresh-image'), 'fresh-image');
    assert.equal(queue.getStats().cachedEntries, 1);
});

test('memory cache stays within its byte and entry budgets', async () => {
    const queue = new PosterArtworkQueue(4, 2, 40);
    await queue.get('a', async () => 'a'.repeat(10));
    await queue.get('b', async () => 'b'.repeat(10));
    await queue.get('c', async () => 'c'.repeat(10));

    const stats = queue.getStats();
    assert.ok(stats.cachedEntries <= 2);
    assert.ok(stats.cachedBytes <= 40);
    assert.equal(await queue.get('a', async () => 'a-new'), 'a-new');
});


test('explicit pending cancellation invalidates in-flight results', async () => {
    const queue = new PosterArtworkQueue(1);
    const gate = deferred();
    let queuedLoaderCalls = 0;
    const first = queue.get('active', () => gate.promise);
    const queued = queue.get('queued', async () => {
        queuedLoaderCalls += 1;
        return 'should-not-run';
    });

    queue.cancelPending();
    assert.equal(await queued, '');
    assert.equal(queuedLoaderCalls, 0);

    gate.resolve('stale-channel-image');
    assert.equal(await first, 'stale-channel-image');
    assert.equal(queue.getStats().cachedEntries, 0);

    await queue.get('retained', async () => 'cached-image');
    queue.cancelPending();
    assert.equal(await queue.get('retained', async () => 'refetched'), 'cached-image');
});


test('channel changes cancel queued work but keep active results cached', async () => {
    const queue = new PosterArtworkQueue(1);
    const gate = deferred();
    let activeStarted = false;
    let cancelledLoaderCalls = 0;
    let otherChannelLoaderCalls = 0;

    const active = queue.get('active-image', async () => {
        activeStarted = true;
        return gate.promise;
    }, false, 'folder:1');
    const queued = queue.get('queued-image', async () => {
        cancelledLoaderCalls += 1;
        return 'must-not-run';
    }, false, 'folder:1');
    const otherChannel = queue.get('other-channel-image', async () => {
        otherChannelLoaderCalls += 1;
        return 'other-channel';
    }, false, 'folder:2');

    assert.equal(activeStarted, true);
    queue.cancelQueued('folder:1');

    assert.equal(await queued, '');
    gate.resolve('completed-poster');
    assert.equal(await active, 'completed-poster');
    assert.equal(queue.peek('active-image'), 'completed-poster');
    assert.equal(await otherChannel, 'other-channel');
    assert.equal(cancelledLoaderCalls, 0);
    assert.equal(otherChannelLoaderCalls, 1);
});

test('default cache retains posters from multiple channels within its budget', async () => {
    const queue = new PosterArtworkQueue();
    for (let index = 0; index < 120; index += 1) {
        await queue.get(`channel-a-${index}`, async () => `image-a-${index}`);
    }
    for (let index = 0; index < 120; index += 1) {
        await queue.get(`channel-b-${index}`, async () => `image-b-${index}`);
    }

    assert.equal(queue.peek('channel-a-0'), 'image-a-0');
    assert.equal(queue.peek('channel-b-119'), 'image-b-119');
    assert.equal(queue.getStats().cachedEntries, 240);
    assert.ok(queue.getStats().cachedBytes <= 48 * 1024 * 1024);
});
