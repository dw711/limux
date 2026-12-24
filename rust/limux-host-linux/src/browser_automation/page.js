// Body of an async function that runs one automation request in the page. It
// runs in its own script world: it shares the DOM with the page, but the page
// cannot see or replace anything defined here.
//
// `request` is a JSON string: {op, params, next_ref, expected_url, parsed}. The
// result is a JSON string: {result, next_ref}, {error: {kind, message},
// next_ref}, or {loading: true} while the page asked for has not arrived.

const { op, params, next_ref: nextRef, expected_url: expectedUrl, parsed } = JSON.parse(request);

const MAX_SNAPSHOT_LINES = 2000;
const MAX_NAME = 200;
const MAX_TEXT = 1000;

const refs = (globalThis.limuxRefs ??= {
  byElement: new Map(),
  byRef: new Map(),
});
// Limux hands out the numbers for all tabs, so a reference to another tab or an
// older page is reported as gone instead of naming a different element.
let nextNumber = nextRef;

class Failure extends Error {
  constructor(kind, message) {
    super(message);
    this.kind = kind;
  }
}
const invalid = (message) => new Failure('invalid', message);
const notFound = (message) => new Failure('not_found', message);

// ---------------------------------------------------------------- elements

// A form and a document show their named controls as properties, before their
// own ones: a field called "localName" hides the form's `localName`. This reads
// such a node through its prototype. Use it for every property of a node that
// can be a form or a document.
const getter = (type, name) => Object.getOwnPropertyDescriptor(type.prototype, name).get;
const nodeTypeOf = getter(Node, 'nodeType');
const localNameOf = getter(Element, 'localName');
const views = new WeakMap();
function of(node) {
  if (!node) {
    return node;
  }
  const kind = nodeTypeOf.call(node);
  if (kind !== Node.DOCUMENT_NODE &&
      (kind !== Node.ELEMENT_NODE || localNameOf.call(node) !== 'form')) {
    return node;
  }
  let view = views.get(node);
  if (!view) {
    const prototype = Object.getPrototypeOf(node);
    view = new Proxy({}, {
      get: (_, name) => {
        const found = Reflect.get(prototype, name, node);
        return typeof found === 'function' ? found.bind(node) : found;
      },
      set: (_, name, value) => Reflect.set(prototype, name, value, node),
    });
    views.set(node, view);
  }
  return view;
}

if ((expectedUrl && of(document).URL !== expectedUrl) || (parsed && of(document).readyState === 'loading')) {
  return JSON.stringify({ loading: true });
}

const tagOf = (element) => localNameOf.call(element).toLowerCase();
const viewOf = (element) => of(of(element).ownerDocument).defaultView;
// A frame that was removed or loaded another page has no window any more.
const isAttached = (element) => of(element).isConnected && Boolean(viewOf(element));
const inputType = (element) =>
  tagOf(element) === 'input' ? (of(element).type || 'text').toLowerCase() : '';
const squash = (text) => (text || '').replace(/\s+/g, ' ').trim();
const clip = (text, length) => (text.length > length ? `${text.slice(0, length)}…` : text);

// Same-origin frames and open shadow trees belong to the page a user sees.
function childRoots(element) {
  const roots = [];
  if (of(element).shadowRoot) {
    roots.push(of(element).shadowRoot);
  }
  const tag = tagOf(element);
  if (tag === 'iframe' || tag === 'frame') {
    try {
      if (of(of(element).contentDocument)?.documentElement) {
        roots.push(of(element).contentDocument);
      }
    } catch {
      // A frame from another origin.
    }
  }
  return roots;
}

function queryAll(selector) {
  const found = [];
  const visit = (root) => {
    found.push(...root.querySelectorAll(selector));
    for (const element of of(root).querySelectorAll('*')) {
      childRoots(element).forEach(visit);
    }
  };
  try {
    visit(document);
  } catch (error) {
    if (error.name === 'SyntaxError') {
      throw invalid(`not a valid CSS selector: ${selector}`);
    }
    throw error;
  }
  return found;
}

function refFor(element) {
  let ref = refs.byElement.get(element);
  if (!ref) {
    ref = `e${nextNumber++}`;
    refs.byElement.set(element, ref);
    refs.byRef.set(ref, element);
  }
  return ref;
}

function forgetRemoved() {
  for (const [ref, element] of refs.byRef) {
    if (!isAttached(element)) {
      refs.byRef.delete(ref);
      refs.byElement.delete(element);
    }
  }
}

function find(selector) {
  const ref = /^@?(e\d+)$/.exec(selector)?.[1];
  if (ref) {
    const element = refs.byRef.get(ref);
    if (!element || !isAttached(element)) {
      throw notFound(`${selector} is not on this page, or no longer; take a new snapshot`);
    }
    return element;
  }
  return queryAll(selector)[0];
}

function target() {
  const element = find(params.selector);
  if (!element) {
    throw notFound(`no element matches ${params.selector}; take a snapshot to see the page`);
  }
  return element;
}

function activeElement() {
  let active = of(document).activeElement;
  for (;;) {
    const inner = active && of(childRoots(active)[0])?.activeElement;
    if (!inner) {
      return active || of(document).body;
    }
    active = inner;
  }
}

const styleOf = (element) => viewOf(element).getComputedStyle(element);

function isVisible(element) {
  const style = styleOf(element);
  if (style.visibility !== 'visible') {
    return false;
  }
  if (style.display === 'contents') {
    return [...of(element).childNodes].some((node) =>
      of(node).nodeType === Node.ELEMENT_NODE ? isVisible(node) : squash(of(node).nodeValue));
  }
  const box = of(element).getBoundingClientRect();
  return box.width > 0 && box.height > 0;
}

const isEnabled = (element) =>
  !of(element).matches(':disabled') && !of(element).closest('[aria-disabled="true"]');

function isChecked(element) {
  if (['checkbox', 'radio'].includes(inputType(element))) {
    return of(element).checked;
  }
  return of(element).getAttribute('aria-checked') === 'true';
}

// ----------------------------------------------------- roles, names, values

const INPUT_ROLES = {
  button: 'button',
  checkbox: 'checkbox',
  color: 'button',
  file: 'button',
  image: 'button',
  number: 'spinbutton',
  radio: 'radio',
  range: 'slider',
  reset: 'button',
  search: 'searchbox',
  submit: 'button',
};
const TAG_ROLES = {
  article: 'article',
  aside: 'complementary',
  button: 'button',
  dialog: 'dialog',
  form: 'form',
  h1: 'heading',
  h2: 'heading',
  h3: 'heading',
  h4: 'heading',
  h5: 'heading',
  h6: 'heading',
  iframe: 'iframe',
  li: 'listitem',
  main: 'main',
  nav: 'navigation',
  ol: 'list',
  option: 'option',
  progress: 'progressbar',
  summary: 'button',
  table: 'table',
  td: 'cell',
  textarea: 'textbox',
  th: 'columnheader',
  tr: 'row',
  ul: 'list',
};
const INTERACTIVE_ROLES = new Set([
  'button',
  'checkbox',
  'combobox',
  'link',
  'listbox',
  'menuitem',
  'menuitemcheckbox',
  'menuitemradio',
  'option',
  'radio',
  'searchbox',
  'slider',
  'spinbutton',
  'switch',
  'tab',
  'textbox',
  'treeitem',
]);
// Roles whose own text is their name. Their content is not listed again.
const NAMED_BY_CONTENT = new Set([
  'button',
  'cell',
  'columnheader',
  'heading',
  'link',
  'menuitem',
  'menuitemcheckbox',
  'menuitemradio',
  'option',
  'tab',
]);

function roleOf(element) {
  const explicit = squash(of(element).getAttribute('role')).split(' ')[0].toLowerCase();
  if (explicit && explicit !== 'none' && explicit !== 'presentation') {
    return explicit;
  }
  const tag = tagOf(element);
  if (tag === 'a') {
    return of(element).hasAttribute('href') ? 'link' : '';
  }
  if (tag === 'input') {
    return inputType(element) === 'hidden' ? '' : INPUT_ROLES[inputType(element)] || 'textbox';
  }
  if (tag === 'select') {
    return of(element).multiple || of(element).size > 1 ? 'listbox' : 'combobox';
  }
  if (tag === 'img') {
    return of(element).getAttribute('alt') === '' ? '' : 'img';
  }
  if (of(element).isContentEditable && !of(of(element).parentElement)?.isContentEditable) {
    return 'textbox';
  }
  return TAG_ROLES[tag] || '';
}

function labelText(element) {
  const ids = squash(of(element).getAttribute('aria-labelledby')).split(' ').filter(Boolean);
  const labelled = ids
    .map((id) => of(of(of(element).getRootNode()).getElementById?.(id))?.textContent)
    .filter(Boolean);
  if (labelled.length) {
    return squash(labelled.join(' '));
  }
  const label = squash(of(element).getAttribute('aria-label'));
  if (label) {
    return label;
  }
  return squash([...(of(element).labels || [])].map((node) => of(node).innerText).join(' '));
}

function contentText(element) {
  const text = squash(of(element).innerText ?? of(element).textContent);
  if (text) {
    return text;
  }
  const image = of(element).querySelector('img[alt], svg title, [aria-label]');
  return squash(
    image && (of(image).getAttribute('alt') || of(image).getAttribute('aria-label') || of(image).textContent),
  );
}

function nameOf(element, role = roleOf(element)) {
  const label = labelText(element);
  if (label) {
    return label;
  }
  if (['submit', 'reset', 'button'].includes(inputType(element))) {
    return of(element).value || (inputType(element) === 'button' ? '' : inputType(element));
  }
  return (
    squash(of(element).getAttribute('alt')) ||
    (NAMED_BY_CONTENT.has(role) || tagOf(element) === 'summary' ? contentText(element) : '') ||
    squash(of(element).getAttribute('title')) ||
    squash(of(element).getAttribute('placeholder'))
  );
}

function valueOf(element) {
  if (tagOf(element) === 'select') {
    return [...of(element).selectedOptions].map((option) => squash(option.label)).join(', ');
  }
  if (['input', 'textarea'].includes(tagOf(element))) {
    return of(element).value;
  }
  return of(element).isContentEditable ? of(element).innerText : '';
}

// ---------------------------------------------------------------- snapshot

const CONTROLS = 'a[href], button, input, select, textarea, img, iframe, [role], [tabindex], [onclick], [contenteditable]';

// A paragraph, list item or cell that holds text and inline markup only.
function plainText(element) {
  if (of(element).shadowRoot || of(element).querySelector(CONTROLS)) {
    return '';
  }
  for (const child of of(element).querySelectorAll('*')) {
    if (of(child).shadowRoot || !styleOf(child).display.startsWith('inline')) {
      return '';
    }
  }
  return squash(of(element).innerText);
}

function snapshot() {
  forgetRemoved();
  const lines = [];
  const found = {};
  let truncated = false;

  const push = (depth, line) => {
    if (lines.length >= MAX_SNAPSHOT_LINES) {
      truncated = true;
      return;
    }
    lines.push(`${'  '.repeat(depth)}- ${line}`);
  };

  const states = (element, role) => {
    const parts = [];
    if (role === 'heading') {
      const level = of(element).getAttribute('aria-level') || tagOf(element).slice(1);
      parts.push(`level=${level}`);
    }
    if (['checkbox', 'radio', 'switch', 'menuitemcheckbox', 'menuitemradio'].includes(role)) {
      if (isChecked(element)) {
        parts.push('checked');
      }
    }
    if (of(element).getAttribute('aria-expanded')) {
      parts.push(of(element).getAttribute('aria-expanded') === 'true' ? 'expanded' : 'collapsed');
    }
    if (of(element).getAttribute('aria-selected') === 'true') {
      parts.push('selected');
    }
    if (!isEnabled(element)) {
      parts.push('disabled');
    }
    if (element === activeElement()) {
      parts.push('focused');
    }
    return parts.map((part) => ` [${part}]`).join('');
  };

  const visitChildren = (element, depth) => {
    const roots = childRoots(element);
    const visit = (node) => {
      if (of(node).nodeType === Node.TEXT_NODE) {
        const text = squash(of(node).nodeValue);
        // The text of a label is already the name of its field.
        const label = of(element).closest('label');
        const names = label?.control && labelText(label.control);
        if (text && !params.interactive && !names) {
          push(depth, `text ${JSON.stringify(clip(text, MAX_TEXT))}`);
        }
      } else if (of(node).nodeType === Node.ELEMENT_NODE) {
        visitElement(node, depth);
      }
    };
    if (tagOf(element) === 'slot' && of(element).assignedNodes().length) {
      of(element).assignedNodes().forEach(visit);
      return;
    }
    if (roots.length) {
      roots.forEach((root) => (of(root).body ? [of(root).body] : of(root).childNodes).forEach(visit));
      return;
    }
    of(element).childNodes.forEach(visit);
  };

  const visitElement = (element, depth) => {
    if (truncated || ['script', 'style', 'noscript', 'template', 'head'].includes(tagOf(element))) {
      return;
    }
    if (of(element).getAttribute('aria-hidden') === 'true') {
      return;
    }
    const style = styleOf(element);
    if (style.display === 'none') {
      return;
    }
    const role = roleOf(element);
    const interactive =
      INTERACTIVE_ROLES.has(role) ||
      (of(element).hasAttribute('onclick') || of(element).tabIndex >= 0) && tagOf(element) !== 'iframe' &&
        !['html', 'body'].includes(tagOf(element));
    const shown = isVisible(element);
    const listed = shown && (interactive || (role && !params.interactive));
    const text = shown && !interactive && role !== 'heading' ? plainText(element) : '';
    if (text && !of(element).closest('label')) {
      if (!params.interactive) {
        push(depth, `${role || 'text'} ${JSON.stringify(clip(text, MAX_TEXT))}`);
      }
      return;
    }
    if (!listed) {
      // A child can be visible in a hidden or zero-size parent.
      visitChildren(element, depth);
      return;
    }

    const label = role || 'clickable';
    let name = nameOf(element, role);
    const byContent = NAMED_BY_CONTENT.has(role) || (!role && !of(element).querySelector('*'));
    if (!name && byContent) {
      name = contentText(element);
    }
    let line = label;
    if (name) {
      line += ` ${JSON.stringify(clip(name, MAX_NAME))}`;
    }
    if (interactive || role === 'heading') {
      const ref = refFor(element);
      found[ref] = { role: label, name: clip(name, MAX_NAME) };
      line += ` [ref=${ref}]`;
    }
    line += states(element, role);
    const editable = ['textbox', 'searchbox', 'spinbutton', 'slider', 'combobox', 'listbox'];
    if (editable.includes(role)) {
      const value = inputType(element) === 'password' && of(element).value ? '••••' : valueOf(element);
      if (value) {
        line += ` value=${JSON.stringify(clip(value, MAX_NAME))}`;
      }
    }
    if (role === 'link') {
      line += ` url=${JSON.stringify(clip(of(element).getAttribute('href') || '', MAX_NAME))}`;
    }
    push(depth, line);

    if (tagOf(element) === 'select') {
      if (!params.interactive) {
        [...of(element).options].forEach((option) =>
          push(depth + 1, `option ${JSON.stringify(squash(option.label))}${option.selected ? ' [selected]' : ''}`));
      }
      return;
    }
    if (editable.includes(role) && valueOf(element)) {
      return;
    }
    // Text inside is already the name. Controls inside, such as a link in a
    // heading or a button in a table cell, still need their own line.
    if (byContent && !of(element).querySelector(CONTROLS)) {
      return;
    }
    visitChildren(element, depth + 1);
  };

  const title = of(document).title;
  const heading = `document ${JSON.stringify(title)}`;
  lines.push(`- ${heading}`);
  if (params.selector) {
    visitElement(target(), 1);
  } else if (of(document).body) {
    visitElement(of(document).body, 1);
  }
  if (truncated) {
    lines.push(`- … cut off after ${MAX_SNAPSHOT_LINES} lines; pass a selector to read one part`);
  }
  return {
    url: location.href,
    title,
    snapshot: lines.join('\n'),
    text: clip(of(of(document).body)?.innerText || '', 100000),
    refs: found,
    truncated,
  };
}

// ----------------------------------------------------------------- actions

function reveal(element) {
  of(element).scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
}

function ready(element) {
  if (!isEnabled(element)) {
    throw invalid(`${params.selector || 'the focused element'} is disabled`);
  }
  reveal(element);
  if (!isVisible(element)) {
    throw invalid(`${params.selector || 'the focused element'} is not visible`);
  }
  return element;
}

const describe = (element) => {
  const name = clip(squash(nameOf(element) || of(element).innerText), 60);
  const id = of(element).getAttribute('id');
  return `<${tagOf(element)}${id ? ` id=${JSON.stringify(id)}` : ''}>${name && ` ${JSON.stringify(name)}`}`;
};

// Whether `inner` is `outer` or inside it, also across shadow roots.
function holds(outer, inner) {
  for (let node = inner; node; node = of(node).parentNode || of(node).host) {
    if (node === outer) {
      return true;
    }
  }
  return false;
}

// What a click at this point of the element's window lands on, or the element
// itself if it is the one, or a label that passes the click on to it.
function hitAt(element, x, y) {
  const hit = of(of(element).getRootNode()).elementFromPoint(x, y);
  if (!hit) {
    return null;
  }
  if (!holds(element, hit) && of(of(hit).closest('label'))?.control !== element) {
    return hit;
  }
  // Something in the page around a frame can cover the frame.
  const frame = viewOf(element).frameElement;
  if (frame) {
    const box = of(frame).getBoundingClientRect();
    const scale = box.width / frame.offsetWidth || 1;
    const outside = (start, border, inner) => start + (border + inner) * scale;
    const around = hitAt(
      frame, outside(box.x, frame.clientLeft, x), outside(box.y, frame.clientTop, y));
    return around === frame ? element : around;
  }
  return element;
}

// Where a click reaches the element. A link that wraps over two lines has a
// box for each, and the middle of the whole can lie outside both.
function clickPoint(element) {
  const center = (box) => ({ x: box.x + box.width / 2, y: box.y + box.height / 2 });
  const whole = center(of(element).getBoundingClientRect());
  const { innerWidth, innerHeight } = window;
  if (!innerWidth || !innerHeight) {
    // A tab that was never shown has no size, so nothing can be hit in it.
    return whole;
  }
  let cover = null;
  const boxes = [...of(element).getClientRects()].filter((box) => box.width && box.height);
  for (const point of [whole, ...boxes.slice(0, 20).map(center)]) {
    const hit = hitAt(element, point.x, point.y);
    if (hit === element) {
      return point;
    }
    cover ??= hit;
  }
  const name = params.selector || 'the element';
  throw invalid(cover
    ? `${name} is covered: a click there would reach ${describe(cover)}`
    : `${name} is outside the visible part of the page`);
}

function fireMouse(element, type, point, detail = 1) {
  const view = viewOf(element);
  const options = {
    bubbles: !/(enter|leave)$/.test(type),
    cancelable: true,
    composed: true,
    view,
    detail,
    button: 0,
    buttons: /down$/.test(type) ? 1 : 0,
    clientX: point.x,
    clientY: point.y,
  };
  const pointer = type.startsWith('pointer');
  const event = pointer
    ? new view.PointerEvent(type, { ...options, pointerId: 1, pointerType: 'mouse', isPrimary: true })
    : new view.MouseEvent(type, options);
  return of(element).dispatchEvent(event);
}

function hover(element, point = clickPoint(element)) {
  for (const type of [
    'pointerover', 'pointerenter', 'mouseover', 'mouseenter', 'pointermove', 'mousemove',
  ]) {
    fireMouse(element, type, point);
  }
}

function click(element, detail = 1) {
  const point = clickPoint(element);
  hover(element, point);
  fireMouse(element, 'pointerdown', point, detail);
  if (fireMouse(element, 'mousedown', point, detail)) {
    const focusable = of(element).closest('a[href], button, input, select, textarea, [tabindex], [contenteditable]');
    if (focusable) {
      of(focusable).focus({ preventScroll: true });
    } else {
      of(activeElement()).blur?.();
    }
  }
  fireMouse(element, 'pointerup', point, detail);
  fireMouse(element, 'mouseup', point, detail);
  if (detail === 1 && typeof of(element).click === 'function') {
    of(element).click();
  } else {
    fireMouse(element, 'click', point, detail);
  }
  return point;
}

function fireInput(element, data) {
  const view = viewOf(element);
  of(element).dispatchEvent(new view.InputEvent('input', {
    bubbles: true, composed: true, data, inputType: 'insertText',
  }));
}

const isTextField = (element) =>
  tagOf(element) === 'textarea' ||
  (tagOf(element) === 'input' &&
    !['button', 'checkbox', 'file', 'hidden', 'image', 'radio', 'reset', 'submit'].includes(inputType(element)));

function editable(element) {
  if (isTextField(element) ? of(element).readOnly : !of(element).isContentEditable) {
    throw invalid(`${params.selector || 'the focused element'} is not an editable field`);
  }
  return ready(element);
}

function fill(element, text) {
  editable(element);
  of(element).focus({ preventScroll: true });
  if (isTextField(element)) {
    of(element).value = text;
    if (text && !of(element).value) {
      throw invalid(`a ${inputType(element)} field does not accept ${JSON.stringify(text)}`);
    }
    fireInput(element, text);
    of(element).dispatchEvent(new Event('change', { bubbles: true }));
    return;
  }
  const page = of(element).ownerDocument;
  of(page).getSelection().selectAllChildren(element);
  of(page).execCommand(text ? 'insertText' : 'delete', false, text);
}

function insertText(element, text) {
  if (of(of(element).ownerDocument).execCommand('insertText', false, text)) {
    return;
  }
  if (isTextField(element)) {
    of(element).value += text;
    fireInput(element, text);
  }
}

const KEY_ALIASES = {
  esc: 'Escape', return: 'Enter', space: ' ', spacebar: ' ', del: 'Delete',
  up: 'ArrowUp', down: 'ArrowDown', left: 'ArrowLeft', right: 'ArrowRight',
  ctrl: 'Control', cmd: 'Meta', option: 'Alt',
};
const KEY_CODES = {
  Backspace: 8, Tab: 9, Enter: 13, Shift: 16, Control: 17, Alt: 18, Escape: 27, ' ': 32,
  PageUp: 33, PageDown: 34, End: 35, Home: 36, ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39,
  ArrowDown: 40, Delete: 46, Meta: 91,
};

function parseKey(combo) {
  // The last part can be the plus sign itself, as in "Control++".
  const parts = combo === '+' ? ['+'] : combo.replace(/\+\+$/, '+Plus').split('+');
  const names = parts.map((part) =>
    part === 'Plus' ? '+' : KEY_ALIASES[part.toLowerCase()] || part);
  const key = names.pop();
  if (!key) {
    throw invalid(`not a key: ${combo}`);
  }
  if (!isCharacter(key) && !(key in KEY_CODES) && !/^F([1-9]|1[0-2])$/.test(key)) {
    throw invalid(`unknown key: ${key}`);
  }
  const unknown = names.find((name) => !['Control', 'Shift', 'Alt', 'Meta'].includes(name));
  if (unknown) {
    throw invalid(`unknown modifier: ${unknown}`);
  }
  return {
    key,
    ctrlKey: names.includes('Control'),
    shiftKey: names.includes('Shift'),
    altKey: names.includes('Alt'),
    metaKey: names.includes('Meta'),
  };
}

// One character, which can take two units of a string, as an emoji does.
const isCharacter = (key) => [...key].length === 1;

function fireKey(element, type, key) {
  const view = viewOf(element);
  const character = isCharacter(key.key);
  const upper = key.key.toUpperCase();
  let code = key.key;
  if (key.key === ' ') {
    code = 'Space';
  } else if (/^[a-z]$/i.test(key.key)) {
    code = `Key${upper}`;
  } else if (/^\d$/.test(key.key)) {
    code = `Digit${key.key}`;
  }
  const keyCode =
    type === 'keypress' && character ? key.key.codePointAt(0)
      : KEY_CODES[key.key] || (character ? upper.codePointAt(0) : 0);
  return of(element).dispatchEvent(new view.KeyboardEvent(type, {
    ...key, code, keyCode, which: keyCode, bubbles: true, cancelable: true, composed: true, view,
  }));
}

function submitFrom(field) {
  const form = field.form;
  if (!form) {
    return;
  }
  const button = [...of(form).elements].find((element) =>
    ['submit', 'image'].includes(inputType(element)) ||
    (tagOf(element) === 'button' && of(element).type === 'submit'));
  if (button) {
    if (isEnabled(button)) {
      button.click();
    }
  } else if ([...of(form).elements].filter(isTextField).length === 1) {
    of(form).requestSubmit();
  }
}

function moveFocus(from, backwards) {
  const stops = queryAll('a[href], button, input, select, textarea, summary, [tabindex], [contenteditable]')
    .filter((element) => of(element).tabIndex >= 0 && isEnabled(element) && isVisible(element));
  const step = backwards ? -1 : 1;
  const at = stops.indexOf(from);
  const next = at < 0 ? (backwards ? stops.length - 1 : 0) : (at + step + stops.length) % stops.length;
  of(stops[next])?.focus();
}

// What the browser would do itself for a real key press.
function keyDefault(element, key) {
  const page = of(element).ownerDocument;
  const command = key.ctrlKey || key.metaKey;
  const text = isTextField(element) || of(element).isContentEditable;
  if (command || key.altKey) {
    if (command && key.key.toLowerCase() === 'a') {
      of(page).execCommand('selectAll');
    }
    return;
  }
  const multiline = tagOf(element) === 'textarea' || of(element).isContentEditable;
  const caret = (direction, unit) =>
    of(page).getSelection().modify(key.shiftKey ? 'extend' : 'move', direction, unit);
  switch (key.key) {
    case 'Enter':
      if (multiline) {
        of(page).execCommand('insertLineBreak');
      } else if (text) {
        of(element).dispatchEvent(new Event('change', { bubbles: true }));
        submitFrom(element);
      } else if (of(element).matches('a[href], button, summary, input')) {
        of(element).click();
      }
      return;
    case 'Tab':
      moveFocus(element, key.shiftKey);
      return;
    case 'Backspace':
      of(page).execCommand('delete');
      return;
    case 'Delete':
      of(page).execCommand('forwardDelete');
      return;
    case 'ArrowLeft':
      caret('backward', 'character');
      return;
    case 'ArrowRight':
      caret('forward', 'character');
      return;
    case 'Home':
      caret('backward', 'lineboundary');
      return;
    case 'End':
      caret('forward', 'lineboundary');
      return;
    default:
  }
  if (!isCharacter(key.key)) {
    return;
  }
  if (text) {
    insertText(element, key.key);
  } else if (key.key === ' ' && of(element).matches('button, summary, input')) {
    of(element).click();
  }
}

function press(element, key) {
  const down = fireKey(element, 'keydown', key);
  const typed = isCharacter(key.key) || key.key === 'Enter';
  if (down && (!typed || fireKey(activeElement(), 'keypress', key))) {
    keyDefault(activeElement(), key);
  }
  fireKey(activeElement(), 'keyup', key);
}

function type(element, text) {
  editable(element);
  if (activeElement() !== element) {
    of(element).focus({ preventScroll: true });
    try {
      of(element).setSelectionRange(of(element).value.length, of(element).value.length);
    } catch {
      // Not a field with a caret position, such as an email or a rich editor.
      if (!isTextField(element)) {
        of(of(element).ownerDocument).getSelection().selectAllChildren(element);
        of(of(element).ownerDocument).getSelection().collapseToEnd();
      }
    }
  }
  for (const character of text) {
    press(element, { key: character === '\n' ? 'Enter' : character });
  }
}

function setChecked(element, checked) {
  if (isChecked(element) !== checked) {
    // A styled checkbox is often hidden, with its label in its place.
    const label = [...(of(element).labels || [])].find(isVisible);
    if (label && !isVisible(element)) {
      ready(label);
      click(label);
    } else {
      click(ready(element));
    }
    if (isChecked(element) !== checked) {
      throw invalid(`${params.selector} did not become ${checked ? 'checked' : 'unchecked'}`);
    }
  }
  return { checked, value: checked };
}

function select(element, value) {
  if (tagOf(element) !== 'select') {
    throw invalid(`${params.selector} is not a select element`);
  }
  ready(element);
  const options = [...of(element).options];
  const option =
    options.find((candidate) => candidate.value === value) ||
    options.find((candidate) => squash(candidate.label) === squash(value));
  if (!option) {
    const labels = options.map((candidate) => JSON.stringify(squash(candidate.label)));
    throw notFound(`no option ${JSON.stringify(value)}; the options are ${clip(labels.join(', '), 500)}`);
  }
  if (option.disabled) {
    throw invalid(`option ${JSON.stringify(value)} is disabled`);
  }
  of(element).focus({ preventScroll: true });
  option.selected = true;
  of(element).dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  of(element).dispatchEvent(new Event('change', { bubbles: true }));
  return { value: of(element).value };
}

function scroll() {
  const scroller = params.selector ? target() : of(document).scrollingElement || of(document).documentElement;
  of(scroller).scrollBy({ left: params.dx || 0, top: params.dy || 0, behavior: 'instant' });
  return { x: of(scroller).scrollLeft, y: of(scroller).scrollTop };
}

function highlight(element) {
  reveal(element);
  const { outline, outlineOffset } = of(element).style;
  of(element).style.outline = '3px solid #f5a623';
  of(element).style.outlineOffset = '2px';
  setTimeout(() => {
    of(element).style.outline = outline;
    of(element).style.outlineOffset = outlineOffset;
  }, 2000);
}

// ----------------------------------------------------------------- finding

const matches = (text, wanted) => {
  const [have, want] = [squash(text), squash(wanted)];
  return params.exact ? have === want : have.toLowerCase().includes(want.toLowerCase());
};

function findBy(kind) {
  const byAttribute = (name, wanted) =>
    queryAll(`[${name}]`).filter((element) => matches(of(element).getAttribute(name), wanted));
  switch (kind) {
    case 'role':
      return queryAll('*').filter((element) => {
        const role = roleOf(element);
        return role === params.role.toLowerCase() && isVisible(element) &&
          (!params.name || matches(nameOf(element, role), params.name));
      });
    case 'text': {
      const holding = queryAll('body, body *, :host > *').filter((element) =>
        !['script', 'style', 'noscript'].includes(tagOf(element)) &&
        isVisible(element) && matches(of(element).innerText ?? '', params.text));
      // The innermost elements, not every ancestor that contains the text.
      return holding.filter((element) =>
        !holding.some((other) => other !== element && of(element).contains(other)));
    }
    case 'label':
      return queryAll('input, select, textarea, button, [role], [contenteditable]')
        .filter((element) => labelText(element) && matches(labelText(element), params.label));
    case 'placeholder':
      return byAttribute('placeholder', params.placeholder);
    case 'alt':
      return byAttribute('alt', params.alt);
    case 'title':
      return byAttribute('title', params.title);
    case 'testid':
      return queryAll('[data-testid]')
        .filter((element) => of(element).getAttribute('data-testid') === params.testid);
    case 'first':
      return queryAll(params.selector).slice(0, 1);
    case 'last':
      return queryAll(params.selector).slice(-1);
    case 'nth':
      return queryAll(params.selector).slice(params.index, params.index + 1);
    default:
      throw invalid(`unknown locator: ${kind}`);
  }
}

function findResult(kind) {
  const found = findBy(kind);
  if (!found.length) {
    throw notFound('no element matches');
  }
  const describe = (element) => ({
    element_ref: `@${refFor(element)}`,
    role: roleOf(element) || tagOf(element),
    name: clip(nameOf(element) || contentText(element), MAX_NAME),
  });
  const listed = found.slice(0, 20).map(describe);
  return { element_ref: listed[0].element_ref, count: found.length, matches: listed };
}

// ----------------------------------------------------------------- waiting

function conditionMet() {
  if (params.selector !== undefined) {
    // A stale reference or a missing element is not ready yet; a selector
    // that can never match is an error.
    try {
      const element = find(params.selector);
      return Boolean(element) && isVisible(element);
    } catch (error) {
      if (error.kind === 'not_found') {
        return false;
      }
      throw error;
    }
  }
  if (params.text_contains !== undefined) {
    return (of(of(document).body)?.innerText || '').includes(params.text_contains);
  }
  if (params.url_contains !== undefined) {
    return location.href.includes(params.url_contains);
  }
  return params.load_state === 'interactive'
    ? of(document).readyState !== 'loading'
    : of(document).readyState === 'complete';
}

function storage() {
  try {
    return params.type === 'session' ? window.sessionStorage : window.localStorage;
  } catch {
    throw invalid('this page has no storage');
  }
}

// ---------------------------------------------------------------- dispatch

const done = (extra) => ({ ok: true, ...extra });
const value = (key, found) => ({ [key]: found, value: found });

const OPERATIONS = {
  snapshot,
  wait: () => ({ ready: conditionMet() }),
  click: () => (click(ready(target())), done()),
  dblclick: () => {
    const element = ready(target());
    click(element);
    fireMouse(element, 'dblclick', click(element, 2), 2);
    return done();
  },
  hover: () => (hover(ready(target())), done()),
  focus: () => {
    const element = ready(target());
    of(element).focus();
    if (activeElement() !== element) {
      throw invalid(`${params.selector} cannot take the focus`);
    }
    return done();
  },
  fill: () => (fill(target(), params.text), done(value('text', params.text))),
  type: () => (type(params.selector ? target() : activeElement(), params.text), done()),
  press: () => {
    const key = parseKey(params.key);
    if (params.selector) {
      of(ready(target())).focus();
    }
    press(activeElement(), key);
    return done();
  },
  keydown: () => (fireKey(activeElement(), 'keydown', parseKey(params.key)), done()),
  keyup: () => (fireKey(activeElement(), 'keyup', parseKey(params.key)), done()),
  check: () => done(setChecked(target(), true)),
  uncheck: () => done(setChecked(target(), false)),
  select: () => done(select(target(), params.value)),
  scroll: () => done(scroll()),
  scroll_into_view: () => (reveal(target()), done()),
  highlight: () => (highlight(target()), done()),
  addstyle: () => {
    // Unlike a style element, this works whatever the page's security policy.
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(params.css);
    of(document).adoptedStyleSheets = [...of(document).adoptedStyleSheets, sheet];
    return done();
  },
  'get.title': () => value('title', of(document).title),
  'get.text': () => {
    const element = target();
    return value('text', of(element).innerText ?? of(element).textContent);
  },
  'get.value': () => value('text', valueOf(target())),
  'get.html': () => value('html', params.selector ? of(target()).outerHTML : of(of(document).documentElement).outerHTML),
  'get.attr': () => ({ value: of(target()).getAttribute(params.name) }),
  'get.count': () => value('count', queryAll(params.selector).length),
  'get.box': () => {
    const { x, y, width, height } = of(target()).getBoundingClientRect();
    return { value: { x, y, width, height } };
  },
  'get.styles': () => {
    const style = styleOf(target());
    if (params.property) {
      return { value: style.getPropertyValue(params.property) };
    }
    return { value: Object.fromEntries([...style].map((name) => [name, style.getPropertyValue(name)])) };
  },
  'is.visible': () => value('visible', isVisible(target())),
  'is.enabled': () => value('enabled', isEnabled(target())),
  'is.checked': () => value('checked', isChecked(target())),
  'storage.get': () => {
    const store = storage();
    return { value: params.key === undefined ? { ...store } : store.getItem(params.key) };
  },
  'storage.set': () => (storage().setItem(params.key, params.value), done()),
  'storage.clear': () => {
    if (params.key === undefined) {
      storage().clear();
    } else {
      storage().removeItem(params.key);
    }
    return done();
  },
};

const reply = (outcome) => JSON.stringify({ ...outcome, next_ref: nextNumber });
try {
  return reply({
    result: op.startsWith('find.') ? findResult(op.slice(5)) : OPERATIONS[op](),
  });
} catch (error) {
  return reply({ error: { kind: error.kind || 'internal', message: String(error.message || error) } });
}
