import assert from 'node:assert/strict';
import test from 'node:test';

import { describeAccountTier } from '../src/accountTierPresentation.ts';

test('premium tier is labeled Premium with a 4 GB limit', () => {
  const result = describeAccountTier({ is_premium: true, max_part_size_bytes: 4_000_000_000 }, false, true);
  assert.equal(result.label, 'Telegram Premium');
  assert.equal(result.detail, '4 GB per upload part');
  assert.equal(result.tone, 'primary');
  assert.equal(result.labelKey, 'common.telegram_premium');
});

test('free tier is labeled Free with a 2 GB limit', () => {
  const result = describeAccountTier({ is_premium: false, max_part_size_bytes: 2_000_000_000 }, false, true);
  assert.equal(result.label, 'Telegram Free');
  assert.equal(result.detail, '2 GB per upload part');
  assert.equal(result.tone, 'neutral');
  assert.equal(result.labelKey, 'common.telegram_free');
});

test('unknown tier is never mislabeled as Free or Premium', () => {
  const pending = describeAccountTier(null, true, true);
  assert.equal(pending.label, 'Checking Telegram plan');
  assert.equal(pending.detail, '2 GB safe limit until verified');
  assert.notEqual(pending.label, 'Telegram Free');
  assert.notEqual(pending.label, 'Telegram Premium');

  const unavailable = describeAccountTier({ is_premium: null, max_part_size_bytes: 2_000_000_000 }, false, true);
  assert.equal(unavailable.label, 'Plan unavailable');
  assert.notEqual(unavailable.label, 'Telegram Free');
  assert.notEqual(unavailable.label, 'Telegram Premium');
});

test('disconnected account is shown as unavailable, not Free', () => {
  const result = describeAccountTier({ is_premium: false, max_part_size_bytes: 2_000_000_000 }, false, false);
  assert.equal(result.label, 'Plan unavailable');
  assert.notEqual(result.label, 'Telegram Free');
});
