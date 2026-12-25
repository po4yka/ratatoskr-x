# API budget

How the cost of X API requests is counted for each account, and how the budget gate stops work before it
contacts the provider.

## Windows

- Cost is counted for one account, one operation class and one fixed window. Usage is stored in the database, so
  a new gate after a restart sees everything that was charged before.
- A window starts at a multiple of the window length since the Unix epoch, and it resets one length later. The
  first reservation in a new window starts from zero usage. Earlier windows stay as history.
- `RATATOSKR__BUDGETS__REQUEST_CAP_PER_WINDOW` is 1000 and `RATATOSKR__BUDGETS__WINDOW_SECONDS` is 900 by
  default.

## Reservations

- The caller reserves before it contacts the provider. The gate accepts when used plus requested cost fits the
  cap, and it knows nothing about provider answers.
- A refused reservation charges nothing and names the time when the window resets. The caller then makes no
  request. A cost above the whole cap is refused with its own error, because waiting does not help.
- Concurrent reservations for one account and class are serialized. When more arrive than fit, exactly the
  remaining allowance is accepted, and the stored usage equals the accepted sum. Different accounts are
  independent.
- A refund names the window that was charged and never takes usage below zero.

## Classes

- `read` covers synchronization and compliance requests. `bookmark_write` covers bookmark changes, and
  any request made only to settle an uncertain change. No such request exists yet.
- Usage, cap, window, refund and locking are separate for each class. A class cannot borrow from another: an
  exhausted read class does not block a write, and an exhausted write class is refused with its own reset time
  even when reads are left.
- The cap of a class is given to its gate. The two configuration keys above are the only configured values; there
  is no separate key for writes.

## Money

Requests that X bills have a second gate, the daily limit in posts and in money, see
[live-bookmark-source](live-bookmark-source.md#daily-limit).

## Inspection

- A dry run can ask whether a cost would fit now. The answer uses the same account, class, clock, window and cap
  as a reservation and names the reset time.
- Inspection creates and changes no row, and it does not promise that a later reservation succeeds.

Test: `crates/x-budget/tests/gate.rs`.
