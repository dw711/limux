// Copies a page's console messages and uncaught errors to Limux. It has to run
// in the page's own world to see them, so it is only added to tabs that are
// under automation, and what it reports is whatever the page lets it see.
(() => {
  const handler = globalThis.webkit?.messageHandlers?.limuxConsole;
  if (!handler) {
    return;
  }
  const { stringify } = JSON;
  const MAX_TEXT = 2000;

  const describe = (value) => {
    if (typeof value === 'string') {
      return value;
    }
    if (value instanceof Error) {
      return `${value.name}: ${value.message}`;
    }
    if (value instanceof Element) {
      return value.cloneNode(false).outerHTML;
    }
    try {
      return typeof value === 'object' && value ? stringify(value) ?? String(value) : String(value);
    } catch {
      return Object.prototype.toString.call(value);
    }
  };

  const report = (kind, level, text) => {
    try {
      handler.postMessage(stringify({ kind, level, text: text.slice(0, MAX_TEXT), url: location.href }));
    } catch {
      // Never let reporting break the page.
    }
  };

  for (const level of ['debug', 'log', 'info', 'warn', 'error']) {
    const original = console[level];
    console[level] = function (...values) {
      report('console', level, values.map(describe).join(' '));
      return original.apply(this, values);
    };
  }
  addEventListener('error', (event) => {
    if (event.target instanceof Element) {
      const source = event.target.src || event.target.href;
      if (source) {
        report('error', 'error', `could not load ${source}`);
      }
      return;
    }
    const place = event.filename ? ` (${event.filename}:${event.lineno}:${event.colno})` : '';
    report('error', 'error', `${event.message}${place}`);
  }, true);
  addEventListener('unhandledrejection', (event) => {
    report('error', 'error', `Unhandled rejection: ${describe(event.reason)}`);
  });
})();
