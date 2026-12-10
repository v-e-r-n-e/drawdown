// The record events of contract version 1, with the rules the board holds each entry to.
//
// The bounds are there to refuse nonsense, not to prove honesty: every limit is far past what one
// person's subscriptions, API keys or home hardware can produce, so an honest entry never meets
// one. The table and a one-line reason for each limit are in README.md ("Plausibility bounds").

export const PROVIDERS = {
  claude: 'Claude',
  codex: 'Codex',
  agy: 'Antigravity',
  api: 'API',
  local: 'Local',
};
export const SUBSCRIPTION = ['claude', 'codex', 'agy'];

// `to-20` holds months whose subscriptions cost up to $20 in all, and so on up.
export const CLASSES = [
  { id: 'to-20', title: 'To $20 a month' },
  { id: 'to-100', title: 'To $100 a month' },
  { id: 'to-200', title: 'To $200 a month' },
  { id: 'over-200', title: 'Over $200 a month' },
];

// The earliest date an entry may start on. No coding-agent log drawdown reads is older.
export const EARLIEST = '2023-01-01';

// Limits shared by several events.
const OUT_PER_TURN = 256_000; // output tokens one billed turn can hold: twice the largest output cap of any current model
const USD_PER_TURN = 500; // dollars one turn can cost at list price: a full long-context turn on the dearest model is under $150
const TURNS_PER_DAY = 2_000_000; // about 23 billed turns a second for 24 hours

// providers: which provider ids may contribute.
//   paid          the three subscriptions and `api`, never `local`
//   subscription  claude, codex, agy only
//   local         `local` only
// period: how start and end must relate (see validate.js, checkPeriod).
// value: 'int' whole numbers, 'cents' rounded to 0.01, 'hundredths' rounded to 0.01 too.
export const EVENTS = [
  {
    id: 'output_day', title: 'Most output in a day', unit: 'tokens', value: 'int',
    providers: 'paid', period: 'day', min: 1, max: 1_000_000_000, perTurn: OUT_PER_TURN,
    caption: 'Output tokens billed in one local calendar day, reasoning included where it is billed as output. Subscriptions and per-token APIs; models on your own hardware have their own record.',
    column: 'Output',
  },
  {
    id: 'output_week', title: 'Most output in seven days', unit: 'tokens', value: 'int',
    providers: 'paid', period: 'week', min: 1, max: 7_000_000_000, perTurn: OUT_PER_TURN,
    caption: 'Output tokens in any seven consecutive local days.',
    column: 'Output',
  },
  {
    id: 'output_month', title: 'Most output in a month', unit: 'tokens', value: 'int',
    providers: 'paid', period: 'month', min: 1, max: 31_000_000_000, perTurn: OUT_PER_TURN,
    caption: 'Output tokens in one calendar month.',
    column: 'Output',
  },
  {
    id: 'value_day', title: 'Biggest day at API rates', unit: 'usd', value: 'cents',
    providers: 'paid', period: 'day', min: 0.01, max: 250_000, perTurn: USD_PER_TURN,
    caption: 'One local day of usage priced at each provider’s pay-per-token rates, with what was really charged for per-token APIs.',
    column: 'At API rates',
  },
  {
    id: 'session_output', title: 'Biggest single session', unit: 'tokens', value: 'int',
    providers: 'paid', period: 'session', min: 1, max: 1_000_000_000, perTurn: OUT_PER_TURN,
    caption: 'Output tokens in one session, from its first turn to its last.',
    column: 'Output',
  },
  {
    id: 'session_turns', title: 'Most turns in a session', unit: 'turns', value: 'int',
    providers: 'paid', period: 'session', min: 1, max: 1_000_000, turnsAtLeastValue: true,
    caption: 'Billed turns in one session.',
    column: 'Turns',
  },
  {
    id: 'streak_days', title: 'Longest streak', unit: 'days', value: 'int',
    providers: 'paid', period: 'streak', min: 1, max: 3_000, turnsAtLeastValue: true,
    caption: 'Consecutive local days with at least one turn.',
    column: 'Days',
  },
  {
    id: 'return_month', title: 'Best return on a plan', unit: 'ratio', value: 'hundredths',
    providers: 'subscription', period: 'full_month', min: 0.01, max: 1_000, classes: CLASSES,
    caption: 'A full calendar month of subscription usage at API rates, divided by what the subscriptions cost that month. Ranked in four classes by that month’s subscription spend.',
    column: 'Return',
  },
  {
    id: 'quota_used', title: 'Most of a weekly limit used', unit: 'percent', value: 'hundredths',
    providers: 'subscription', period: 'windows', min: 0.01, max: 100,
    caption: 'How much of a weekly limit was used by the time it reset, averaged over one account’s last four closed weekly windows.',
    column: 'Used',
  },
  {
    id: 'local_output_day', title: 'Most output from your own hardware in a day', unit: 'tokens', value: 'int',
    providers: 'local', period: 'day', min: 1, max: 1_000_000_000, perTurn: OUT_PER_TURN,
    caption: 'Output tokens in one local day from models served on your own machines. Kept apart so a rig at home does not swamp the records that cost money to set.',
    column: 'Output',
  },
];

export const EVENT = Object.fromEntries(EVENTS.map(e => [e.id, e]));
export const MAX_TURNS = 100_000_000;
export { TURNS_PER_DAY };

// What GET /api/board lists for each event.
export function publicEvent(e) {
  const out = { id: e.id, title: e.title, unit: e.unit };
  if (e.classes) out.classes = e.classes.map(c => c.id);
  return out;
}
