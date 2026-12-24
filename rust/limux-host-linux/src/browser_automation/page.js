// Body of an async function that runs one automation request in the page. It
// runs in its own script world: it shares the DOM with the page, but the page
// cannot see or replace anything defined here.
//
// `request` is a JSON string: {op, params, next_ref, expected_url, parsed}. The
// result is a JSON string: {result, next_ref}, {error: {kind, message},
// next_ref}, or {loading: true} while the page asked for has not arrived.

const { op, params, next_ref: nextRef, expected_url: expectedUrl, parsed } = JSON.parse(request);

if ((expectedUrl && document.URL !== expectedUrl) || (parsed && document.readyState === 'loading')) {
  return JSON.stringify({ loading: true });
}

const MAX_SNAPSHOT_LINES = 2000;
const MAX_NAME = 200;
const MAX_TEXT = 1000;

const refs = (globalThis.limuxRefs ??= {
  next: 1,
  byElement: new Map(),
  byRef: new Map(),
});
// Numbers go on where the previous page stopped, so a reference from an older
// page is reported as gone instead of naming a different element.
refs.next = Math.max(refs.next, nextRef);

class Failure extends Error {
  constructor(kind, message) {
    super(message);
    this.kind = kind;
  }
}
const invalid = (message) => new Failure('invalid', message);
const notFound = (message) => new Failure('not_found', message);

// ---------------------------------------------------------------- elements

const tagOf = (element) => (element.localName || '').toLowerCase();
const inputType = (element) =>
  tagOf(element) === 'input' ? (element.type || 'text').toLowerCase() : '';
const squash = (text) => (text || '').replace(/\s+/g, ' ').trim();
const clip = (text, length) => (text.length > length ? `${text.slice(0, length)}…` : text);

// Same-origin frames and open shadow trees belong to the page a user sees.
function childRoots(element) {
  const roots = [];
  if (element.shadowRoot) {
    roots.push(element.shadowRoot);
  }
  const tag = tagOf(element);
  if (tag === 'iframe' || tag === 'frame') {
    try {
      if (element.contentDocument?.documentElement) {
        roots.push(element.contentDocument);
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
    for (const element of root.querySelectorAll('*')) {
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
    ref = `e${refs.next++}`;
    refs.byElement.set(element, ref);
    refs.byRef.set(ref, element);
  }
  return ref;
}

function forgetRemoved() {
  for (const [ref, element] of refs.byRef) {
    if (!element.isConnected) {
      refs.byRef.delete(ref);
      refs.byElement.delete(element);
    }
  }
}

function find(selector) {
  const ref = /^@?(e\d+)$/.exec(selector)?.[1];
  if (ref) {
    const element = refs.byRef.get(ref);
    if (!element?.isConnected) {
      throw notFound(`${selector} is no longer on the page; take a new snapshot`);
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
  let active = document.activeElement;
  for (;;) {
    const inner = active && childRoots(active)[0]?.activeElement;
    if (!inner) {
      return active || document.body;
    }
    active = inner;
  }
}

const styleOf = (element) => element.ownerDocument.defaultView.getComputedStyle(element);

function isVisible(element) {
  const style = styleOf(element);
  if (style.visibility !== 'visible') {
    return false;
  }
  if (style.display === 'contents') {
    return [...element.childNodes].some((node) =>
      node.nodeType === Node.ELEMENT_NODE ? isVisible(node) : squash(node.nodeValue));
  }
  const box = element.getBoundingClientRect();
  return box.width > 0 && box.height > 0;
}

const isEnabled = (element) =>
  !element.matches(':disabled') && !element.closest('[aria-disabled="true"]');

function isChecked(element) {
  if (['checkbox', 'radio'].includes(inputType(element))) {
    return element.checked;
  }
  return element.getAttribute('aria-checked') === 'true';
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
  const explicit = squash(element.getAttribute('role')).split(' ')[0].toLowerCase();
  if (explicit && explicit !== 'none' && explicit !== 'presentation') {
    return explicit;
  }
  const tag = tagOf(element);
  if (tag === 'a') {
    return element.hasAttribute('href') ? 'link' : '';
  }
  if (tag === 'input') {
    return inputType(element) === 'hidden' ? '' : INPUT_ROLES[inputType(element)] || 'textbox';
  }
  if (tag === 'select') {
    return element.multiple || element.size > 1 ? 'listbox' : 'combobox';
  }
  if (tag === 'img') {
    return element.getAttribute('alt') === '' ? '' : 'img';
  }
  if (element.isContentEditable && !element.parentElement?.isContentEditable) {
    return 'textbox';
  }
  return TAG_ROLES[tag] || '';
}

function labelText(element) {
  const ids = squash(element.getAttribute('aria-labelledby')).split(' ').filter(Boolean);
  const labelled = ids
    .map((id) => element.getRootNode().getElementById?.(id)?.textContent)
    .filter(Boolean);
  if (labelled.length) {
    return squash(labelled.join(' '));
  }
  const label = squash(element.getAttribute('aria-label'));
  if (label) {
    return label;
  }
  return squash([...(element.labels || [])].map((node) => node.innerText).join(' '));
}

function contentText(element) {
  const text = squash(element.innerText ?? element.textContent);
  if (text) {
    return text;
  }
  const image = element.querySelector('img[alt], svg title, [aria-label]');
  return squash(
    image && (image.getAttribute('alt') || image.getAttribute('aria-label') || image.textContent),
  );
}

function nameOf(element, role = roleOf(element)) {
  const label = labelText(element);
  if (label) {
    return label;
  }
  if (['submit', 'reset', 'button'].includes(inputType(element))) {
    return element.value || (inputType(element) === 'button' ? '' : inputType(element));
  }
  return (
    squash(element.getAttribute('alt')) ||
    (NAMED_BY_CONTENT.has(role) || tagOf(element) === 'summary' ? contentText(element) : '') ||
    squash(element.getAttribute('title')) ||
    squash(element.getAttribute('placeholder'))
  );
}

function valueOf(element) {
  if (tagOf(element) === 'select') {
    return [...element.selectedOptions].map((option) => squash(option.label)).join(', ');
  }
  if (['input', 'textarea'].includes(tagOf(element))) {
    return element.value;
  }
  return element.isContentEditable ? element.innerText : '';
}

// ---------------------------------------------------------------- snapshot

const CONTROLS = 'a[href], button, input, select, textarea, img, iframe, [role], [tabindex], [onclick], [contenteditable]';

// A paragraph, list item or cell that holds text and inline markup only.
function plainText(element) {
  if (element.shadowRoot || element.querySelector(CONTROLS)) {
    return '';
  }
  for (const child of element.querySelectorAll('*')) {
    if (child.shadowRoot || !styleOf(child).display.startsWith('inline')) {
      return '';
    }
  }
  return squash(element.innerText);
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
      const level = element.getAttribute('aria-level') || tagOf(element).slice(1);
      parts.push(`level=${level}`);
    }
    if (['checkbox', 'radio', 'switch', 'menuitemcheckbox', 'menuitemradio'].includes(role)) {
      if (isChecked(element)) {
        parts.push('checked');
      }
    }
    if (element.getAttribute('aria-expanded')) {
      parts.push(element.getAttribute('aria-expanded') === 'true' ? 'expanded' : 'collapsed');
    }
    if (element.getAttribute('aria-selected') === 'true') {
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
      if (node.nodeType === Node.TEXT_NODE) {
        const text = squash(node.nodeValue);
        // The text of a label is already the name of its field.
        const label = element.closest('label');
        const names = label?.control && labelText(label.control);
        if (text && !params.interactive && !names) {
          push(depth, `text ${JSON.stringify(clip(text, MAX_TEXT))}`);
        }
      } else if (node.nodeType === Node.ELEMENT_NODE) {
        visitElement(node, depth);
      }
    };
    if (tagOf(element) === 'slot' && element.assignedNodes().length) {
      element.assignedNodes().forEach(visit);
      return;
    }
    if (roots.length) {
      roots.forEach((root) => (root.body ? [root.body] : root.childNodes).forEach(visit));
      return;
    }
    element.childNodes.forEach(visit);
  };

  const visitElement = (element, depth) => {
    if (truncated || ['script', 'style', 'noscript', 'template', 'head'].includes(tagOf(element))) {
      return;
    }
    if (element.getAttribute('aria-hidden') === 'true') {
      return;
    }
    const style = styleOf(element);
    if (style.display === 'none') {
      return;
    }
    const role = roleOf(element);
    const interactive =
      INTERACTIVE_ROLES.has(role) ||
      (element.hasAttribute('onclick') || element.tabIndex >= 0) && tagOf(element) !== 'iframe' &&
        !['html', 'body'].includes(tagOf(element));
    const shown = isVisible(element);
    const listed = shown && (interactive || (role && !params.interactive));
    const text = shown && !interactive && role !== 'heading' ? plainText(element) : '';
    if (text && !element.closest('label')) {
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
    const byContent = NAMED_BY_CONTENT.has(role) || (!role && !element.querySelector('*'));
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
      const value = inputType(element) === 'password' && element.value ? '••••' : valueOf(element);
      if (value) {
        line += ` value=${JSON.stringify(clip(value, MAX_NAME))}`;
      }
    }
    if (role === 'link') {
      line += ` url=${JSON.stringify(clip(element.getAttribute('href') || '', MAX_NAME))}`;
    }
    push(depth, line);

    if (tagOf(element) === 'select') {
      if (!params.interactive) {
        [...element.options].forEach((option) =>
          push(depth + 1, `option ${JSON.stringify(squash(option.label))}${option.selected ? ' [selected]' : ''}`));
      }
      return;
    }
    if (editable.includes(role) && valueOf(element)) {
      return;
    }
    // Text inside is already the name. Controls inside, such as a link in a
    // heading or a button in a table cell, still need their own line.
    if (byContent && !element.querySelector(CONTROLS)) {
      return;
    }
    visitChildren(element, depth + 1);
  };

  const title = document.title;
  const heading = `document ${JSON.stringify(title)}`;
  lines.push(`- ${heading}`);
  if (params.selector) {
    visitElement(target(), 1);
  } else if (document.body) {
    visitElement(document.body, 1);
  }
  if (truncated) {
    lines.push(`- … cut off after ${MAX_SNAPSHOT_LINES} lines; pass a selector to read one part`);
  }
  return {
    url: location.href,
    title,
    snapshot: lines.join('\n'),
    text: clip(document.body?.innerText || '', 100000),
    refs: found,
    truncated,
  };
}

// ----------------------------------------------------------------- actions

function reveal(element) {
  element.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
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

function fireMouse(element, type, detail = 1) {
  const view = element.ownerDocument.defaultView;
  const box = element.getBoundingClientRect();
  const options = {
    bubbles: !/(enter|leave)$/.test(type),
    cancelable: true,
    composed: true,
    view,
    detail,
    button: 0,
    buttons: /down$/.test(type) ? 1 : 0,
    clientX: box.x + box.width / 2,
    clientY: box.y + box.height / 2,
  };
  const pointer = type.startsWith('pointer');
  const event = pointer
    ? new view.PointerEvent(type, { ...options, pointerId: 1, pointerType: 'mouse', isPrimary: true })
    : new view.MouseEvent(type, options);
  return element.dispatchEvent(event);
}

function hover(element) {
  for (const type of [
    'pointerover', 'pointerenter', 'mouseover', 'mouseenter', 'pointermove', 'mousemove',
  ]) {
    fireMouse(element, type);
  }
}

function click(element, detail = 1) {
  hover(element);
  fireMouse(element, 'pointerdown', detail);
  if (fireMouse(element, 'mousedown', detail)) {
    const focusable = element.closest('a[href], button, input, select, textarea, [tabindex], [contenteditable]');
    if (focusable) {
      focusable.focus({ preventScroll: true });
    } else {
      activeElement().blur?.();
    }
  }
  fireMouse(element, 'pointerup', detail);
  fireMouse(element, 'mouseup', detail);
  if (detail === 1 && typeof element.click === 'function') {
    element.click();
  } else {
    fireMouse(element, 'click', detail);
  }
}

function fireInput(element, data) {
  const view = element.ownerDocument.defaultView;
  element.dispatchEvent(new view.InputEvent('input', {
    bubbles: true, composed: true, data, inputType: 'insertText',
  }));
}

const isTextField = (element) =>
  tagOf(element) === 'textarea' ||
  (tagOf(element) === 'input' &&
    !['button', 'checkbox', 'file', 'hidden', 'image', 'radio', 'reset', 'submit'].includes(inputType(element)));

function editable(element) {
  if (isTextField(element) ? element.readOnly : !element.isContentEditable) {
    throw invalid(`${params.selector || 'the focused element'} is not an editable field`);
  }
  return ready(element);
}

function fill(element, text) {
  editable(element);
  element.focus({ preventScroll: true });
  if (isTextField(element)) {
    element.value = text;
    if (text && !element.value) {
      throw invalid(`a ${inputType(element)} field does not accept ${JSON.stringify(text)}`);
    }
    fireInput(element, text);
    element.dispatchEvent(new Event('change', { bubbles: true }));
    return;
  }
  const page = element.ownerDocument;
  page.getSelection().selectAllChildren(element);
  page.execCommand(text ? 'insertText' : 'delete', false, text);
}

function insertText(element, text) {
  if (element.ownerDocument.execCommand('insertText', false, text)) {
    return;
  }
  if (isTextField(element)) {
    element.value += text;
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
  if (key.length > 1 && !(key in KEY_CODES) && !/^F([1-9]|1[0-2])$/.test(key)) {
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

function fireKey(element, type, key) {
  const view = element.ownerDocument.defaultView;
  const character = key.key.length === 1;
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
    type === 'keypress' && character ? key.key.charCodeAt(0)
      : KEY_CODES[key.key] || (character ? upper.charCodeAt(0) : 0);
  return element.dispatchEvent(new view.KeyboardEvent(type, {
    ...key, code, keyCode, which: keyCode, bubbles: true, cancelable: true, composed: true, view,
  }));
}

function submitFrom(field) {
  const form = field.form;
  if (!form) {
    return;
  }
  const button = [...form.elements].find((element) =>
    ['submit', 'image'].includes(inputType(element)) ||
    (tagOf(element) === 'button' && element.type === 'submit'));
  if (button) {
    if (isEnabled(button)) {
      button.click();
    }
  } else if ([...form.elements].filter(isTextField).length === 1) {
    form.requestSubmit();
  }
}

function moveFocus(from, backwards) {
  const stops = queryAll('a[href], button, input, select, textarea, summary, [tabindex], [contenteditable]')
    .filter((element) => element.tabIndex >= 0 && isEnabled(element) && isVisible(element));
  const step = backwards ? -1 : 1;
  const at = stops.indexOf(from);
  const next = at < 0 ? (backwards ? stops.length - 1 : 0) : (at + step + stops.length) % stops.length;
  stops[next]?.focus();
}

// What the browser would do itself for a real key press.
function keyDefault(element, key) {
  const page = element.ownerDocument;
  const command = key.ctrlKey || key.metaKey;
  const text = isTextField(element) || element.isContentEditable;
  if (command || key.altKey) {
    if (command && key.key.toLowerCase() === 'a') {
      page.execCommand('selectAll');
    }
    return;
  }
  const multiline = tagOf(element) === 'textarea' || element.isContentEditable;
  const caret = (direction, unit) =>
    page.getSelection().modify(key.shiftKey ? 'extend' : 'move', direction, unit);
  switch (key.key) {
    case 'Enter':
      if (multiline) {
        page.execCommand('insertLineBreak');
      } else if (text) {
        element.dispatchEvent(new Event('change', { bubbles: true }));
        submitFrom(element);
      } else if (element.matches('a[href], button, summary, input')) {
        element.click();
      }
      return;
    case 'Tab':
      moveFocus(element, key.shiftKey);
      return;
    case 'Backspace':
      page.execCommand('delete');
      return;
    case 'Delete':
      page.execCommand('forwardDelete');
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
  if (key.key.length !== 1) {
    return;
  }
  if (text) {
    insertText(element, key.key);
  } else if (key.key === ' ' && element.matches('button, summary, input')) {
    element.click();
  }
}

function press(element, key) {
  const down = fireKey(element, 'keydown', key);
  const typed = key.key.length === 1 || key.key === 'Enter';
  if (down && (!typed || fireKey(activeElement(), 'keypress', key))) {
    keyDefault(activeElement(), key);
  }
  fireKey(activeElement(), 'keyup', key);
}

function type(element, text) {
  editable(element);
  if (activeElement() !== element) {
    element.focus({ preventScroll: true });
    try {
      element.setSelectionRange(element.value.length, element.value.length);
    } catch {
      // Not a field with a caret position, such as an email or a rich editor.
      if (!isTextField(element)) {
        element.ownerDocument.getSelection().selectAllChildren(element);
        element.ownerDocument.getSelection().collapseToEnd();
      }
    }
  }
  for (const character of text) {
    press(element, { key: character === '\n' ? 'Enter' : character });
  }
}

function setChecked(element, checked) {
  if (isChecked(element) !== checked) {
    ready(element);
    click(element);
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
  const options = [...element.options];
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
  element.focus({ preventScroll: true });
  option.selected = true;
  element.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  element.dispatchEvent(new Event('change', { bubbles: true }));
  return { value: element.value };
}

function scroll() {
  const scroller = params.selector ? target() : document.scrollingElement || document.documentElement;
  scroller.scrollBy({ left: params.dx || 0, top: params.dy || 0, behavior: 'instant' });
  return { x: scroller.scrollLeft, y: scroller.scrollTop };
}

function highlight(element) {
  reveal(element);
  const { outline, outlineOffset } = element.style;
  element.style.outline = '3px solid #f5a623';
  element.style.outlineOffset = '2px';
  setTimeout(() => {
    element.style.outline = outline;
    element.style.outlineOffset = outlineOffset;
  }, 2000);
}

// ----------------------------------------------------------------- finding

const matches = (text, wanted) => {
  const [have, want] = [squash(text), squash(wanted)];
  return params.exact ? have === want : have.toLowerCase().includes(want.toLowerCase());
};

function findBy(kind) {
  const byAttribute = (name, wanted) =>
    queryAll(`[${name}]`).filter((element) => matches(element.getAttribute(name), wanted));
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
        isVisible(element) && matches(element.innerText ?? '', params.text));
      // The innermost elements, not every ancestor that contains the text.
      return holding.filter((element) =>
        !holding.some((other) => other !== element && element.contains(other)));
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
        .filter((element) => element.getAttribute('data-testid') === params.testid);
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
    return (document.body?.innerText || '').includes(params.text_contains);
  }
  if (params.url_contains !== undefined) {
    return location.href.includes(params.url_contains);
  }
  return params.load_state === 'interactive'
    ? document.readyState !== 'loading'
    : document.readyState === 'complete';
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
    click(element, 2);
    fireMouse(element, 'dblclick', 2);
    return done();
  },
  hover: () => (hover(ready(target())), done()),
  focus: () => {
    const element = ready(target());
    element.focus();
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
      ready(target()).focus();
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
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    return done();
  },
  'get.title': () => value('title', document.title),
  'get.text': () => {
    const element = target();
    return value('text', element.innerText ?? element.textContent);
  },
  'get.value': () => value('text', valueOf(target())),
  'get.html': () => value('html', params.selector ? target().outerHTML : document.documentElement.outerHTML),
  'get.attr': () => ({ value: target().getAttribute(params.name) }),
  'get.count': () => value('count', queryAll(params.selector).length),
  'get.box': () => {
    const { x, y, width, height } = target().getBoundingClientRect();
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

const reply = (outcome) => JSON.stringify({ ...outcome, next_ref: refs.next });
try {
  return reply({
    result: op.startsWith('find.') ? findResult(op.slice(5)) : OPERATIONS[op](),
  });
} catch (error) {
  return reply({ error: { kind: error.kind || 'internal', message: String(error.message || error) } });
}
