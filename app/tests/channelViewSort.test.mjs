import assert from 'node:assert/strict';
import test from 'node:test';

import {
    sortByChannelView,
    sortReleaseYear,
} from '../src/channelViewSort.ts';

function row(name, year, timestamp = 0, messageId = 0) {
    return { name, year, timestamp, messageId };
}

test('year sorts keep dated items in year order and put missing years last', () => {
    const items = [
        row('Camera', null, 1, 1),
        row('Dune', 2021, 2, 2),
        row('Arrival', 2016, 3, 3),
        row('Notes', null, 4, 4),
    ];

    assert.deepEqual(
        sortByChannelView(items, 'yearAsc', item => item).map(item => item.name),
        ['Arrival', 'Dune', 'Camera', 'Notes'],
    );
    assert.deepEqual(
        sortByChannelView(items, 'yearDesc', item => item).map(item => item.name),
        ['Dune', 'Arrival', 'Notes', 'Camera'],
    );
});

test('a folder with no year of its own uses the years of the files inside it', () => {
    assert.equal(sortReleaseYear('yearAsc', null, [2021, 2016]), 2016);
    assert.equal(sortReleaseYear('yearDesc', null, [2021, 2016]), 2021);
    assert.equal(sortReleaseYear('yearAsc', 1999, [2021]), 1999);
    assert.equal(sortReleaseYear('yearDesc', null, [null, undefined]), null);
});
