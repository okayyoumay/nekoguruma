import type { ReactiveController, ReactiveControllerHost } from 'lit';

/** The wait between the end of one read and the next. */
const INTERVAL_MS = 2_000;
/** The time without user input after which polling stops. */
const IDLE_LIMIT_MS = 15 * 60_000;
/** The events that count as user input. */
const INPUT_EVENTS = ['pointerdown', 'pointermove', 'keydown', 'wheel'] as const;

/**
 * One read of what is polled. `stale` answers true once a later `resume`, or the element's
 * removal, has replaced this read, whose answer is then to be dropped. Resolves to false when
 * there is nothing more to poll.
 */
export type Tick = (stale: () => boolean) => Promise<boolean>;

/**
 * Calls `tick` when its element appears and every two seconds after that, under the rules that
 * keep an unattended screen from holding the operator's session open (design 9.6, ADR-573): no
 * call while the page is hidden (it goes on when the page is shown again), and none after 15
 * minutes without user input until `resume` is called. The job view reads its job through one, and
 * the on-site approval sends a person's choice to the agent through another (ADR-582).
 */
export class Poller implements ReactiveController {
  /** Whether polling has stopped for want of user input. */
  idle = false;

  private readonly host: ReactiveControllerHost;
  private readonly tick: Tick;
  private lastInput = 0;
  private generation = 0;
  private finished = false;
  private timer: ReturnType<typeof setTimeout> | undefined;

  constructor(host: ReactiveControllerHost, tick: Tick) {
    this.host = host;
    this.tick = tick;
    host.addController(this);
  }

  hostConnected(): void {
    for (const type of INPUT_EVENTS) {
      window.addEventListener(type, this.onInput, { capture: true, passive: true });
    }
    document.addEventListener('visibilitychange', this.onVisibility);
    this.resume();
  }

  hostDisconnected(): void {
    for (const type of INPUT_EVENTS) {
      window.removeEventListener(type, this.onInput, { capture: true });
    }
    document.removeEventListener('visibilitychange', this.onVisibility);
    this.cancelPending();
  }

  /** Polls from now on, as after a user's input: at once, then every two seconds. */
  resume(): void {
    this.cancelPending();
    this.lastInput = Date.now();
    this.finished = false;
    this.idle = false;
    this.host.requestUpdate();
    void this.run();
  }

  private cancelPending(): void {
    this.generation += 1;
    clearTimeout(this.timer);
    this.timer = undefined;
  }

  // Input after the limit does not count: only `resume` starts polling again.
  private readonly onInput = (): void => {
    if (!this.pastLimit()) this.lastInput = Date.now();
  };

  // The wall clock, which also counts the time a device slept.
  private pastLimit(): boolean {
    return Date.now() - this.lastInput >= IDLE_LIMIT_MS;
  }

  private readonly onVisibility = (): void => {
    if (document.visibilityState === 'hidden') {
      this.cancelPending();
    } else if (!this.finished && !this.idle) {
      this.cancelPending();
      void this.run();
    }
  };

  private async run(): Promise<void> {
    if (this.finished || document.visibilityState === 'hidden') return;
    if (this.pastLimit()) {
      this.idle = true;
      this.host.requestUpdate();
      return;
    }
    const generation = this.generation;
    const stale = (): boolean => generation !== this.generation;
    const more = await this.tick(stale);
    if (stale()) return;
    if (!more) {
      this.finished = true;
      return;
    }
    this.timer = setTimeout(() => void this.run(), INTERVAL_MS);
  }
}
