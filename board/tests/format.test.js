// How values and dates read on the page.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { tokens, usd, ratio, percent, day, month, range, when, valueText, valueExact, esc } from '../src/format.js';
import { EVENT } from '../src/events.js';

test('token counts read 18.23M, with the exact figure kept for the title', () => {
  assert.equal(tokens(18_234_567), '18.23M');
  assert.equal(tokens(1_204_000_000), '1.20B');
  assert.equal(tokens(999_999_999), '1.00B');
  assert.equal(tokens(999_949), '999.9K');
  assert.equal(tokens(999_950), '1.00M');
  assert.equal(tokens(812_400), '812.4K');
  assert.equal(tokens(940), '940');
  assert.equal(valueExact(EVENT.output_day, 18_234_567, 5123), '18,234,567 output tokens, from 5,123 turns');
});

test('dollars, returns and percentages', () => {
  assert.equal(usd(1234.5), '$1,234.50');
  assert.equal(usd(250000), '$250,000.00');
  assert.equal(ratio(17.84), '17.8×');
  assert.equal(ratio(4), '4.0×');
  assert.equal(percent(97.25), '97.3%');
  assert.equal(percent(98), '98%');
  assert.equal(valueText(EVENT.value_day, 2094.13), '$2,094.13');
  assert.equal(valueText(EVENT.session_turns, 2868), '2,868');
});

test('days, ranges and months', () => {
  assert.equal(day('2026-11-14'), '14 Nov 2026');
  assert.equal(range('2026-11-08', '2026-11-14'), '8–14 Nov 2026');
  assert.equal(range('2026-10-28', '2026-11-03'), '28 Oct – 3 Nov 2026');
  assert.equal(range('2025-12-28', '2026-01-03'), '28 Dec 2025 – 3 Jan 2026');
  assert.equal(range('2026-11-14', '2026-11-14'), '14 Nov 2026');
  assert.equal(month('2026-11-01'), 'November 2026');
  assert.equal(when(EVENT.output_month, '2026-11-01', '2026-11-30'), 'November 2026');
  assert.equal(when(EVENT.return_month, '2026-10-01', '2026-10-31'), 'October 2026');
  assert.equal(when(EVENT.output_week, '2026-11-08', '2026-11-14'), '8–14 Nov 2026');
});

test('esc() covers the five HTML-significant characters', () => {
  assert.equal(esc(`<a href="x">'&'</a>`), '&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;');
  assert.equal(esc(null), '');
});
