const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { test } = require('node:test');
const { join } = require('node:path');
const vm = require('node:vm');
const inspector = require('node:inspector');

const repoRoot = join(__dirname, '..');

const loadGeminiUploadHelpers = (processOverrides = {}) => {
  const source = readFileSync(join(repoRoot, 'src', 'gemini_upload.js'), 'utf8');
  const context = {
    console,
    module: { exports: {} },
    exports: {},
    process: {
      argv: ['node', 'token', '/tmp/example.png', 'image'],
      env: { ASK_BRIDGE_UPLOAD_NO_AUTORUN: '1' },
      exit: () => {},
      ...processOverrides,
    },
    require,
    URL,
    setTimeout,
    clearTimeout,
    window: {
      getComputedStyle: (el) => (el && el.__style) || { display: 'block', visibility: 'visible', opacity: '1' },
    },
    fetch: () => {
      throw new Error('fetch is not available in unit test');
    },
    WebSocket: class {
      constructor() {
        throw new Error('WebSocket is not available in unit test');
      }
    },
  };
  vm.runInNewContext(source, context, { filename: 'gemini_upload.js' });
  return context.module.exports;
};

const makeFakeCdp = (handlers) => {
  const calls = [];
  const listeners = new Map();
  return {
    calls,
    emit(eventName, params) {
      const fn = listeners.get(eventName);
      if (fn) {
        listeners.delete(eventName);
        fn(params);
      }
    },
    call: async (method, params = {}) => {
      calls.push({ method, params });
      return handlers(method, params, calls);
    },
    onceEvent: (eventName) => new Promise((resolve) => {
      listeners.set(eventName, resolve);
    }),
  };
};

const makeAriaStepHarness = ({
  ariaControls,
  ariaOwns,
  menuHiddenStep2Attempts = 0,
  ambiguousMenuItems = false,
}) => {
  const calls = [];
  const listeners = new Map();
  let cdp;
  let step2Attempts = 0;
  let menuVisible = menuHiddenStep2Attempts === 0;
  const menuIds = Array.from(new Set(
    [ariaControls, ariaOwns]
      .filter(Boolean)
      .flatMap((raw) => String(raw).trim().split(/\s+/).filter(Boolean)),
  ));
  const document = {
    body: { tagName: 'BODY' },
    documentElement: { tagName: 'HTML' },
    querySelectorAll: (selector) => (
      selector === '[role="menu"], [role="listbox"], .mat-mdc-menu-panel, .cdk-overlay-pane'
        ? menus
        : []
    ),
    getElementById: (id) => menus.find((menu) => menu.id === id) || null,
  };
  const window = {
    location: { origin: 'https://gemini.google.com' },
    document,
    getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  };
  function HTMLInputElement() {}
  HTMLInputElement.prototype.click = () => {};
  const input = Object.create(HTMLInputElement.prototype);
  Object.assign(input, {
    ownerDocument: document,
    tagName: 'INPUT',
    type: 'file',
  });
  const uploadItem = {
    textContent: 'Upload files',
    getAttribute: () => null,
    getBoundingClientRect: () => ({ width: 160, height: 40 }),
    click: () => input.click(),
  };
  const menus = menuIds.map((id) => ({
    id,
    ownerDocument: document,
    matches: () => true,
    querySelector: () => null,
    querySelectorAll: () => (
      ambiguousMenuItems ? [uploadItem, { ...uploadItem }] : [uploadItem]
    ),
    getBoundingClientRect: () => (
      menuVisible ? { width: 200, height: 120 } : { width: 0, height: 0 }
    ),
    contains: (node) => node === input,
  }));
  input.parentNode = menus[0];
  const uploadBtn = {
    tagName: 'BUTTON',
    textContent: 'Add files',
    getAttribute(name) {
      if (name === 'aria-controls') return ariaControls;
      if (name === 'aria-owns') return ariaOwns;
      if (name === 'aria-label') return 'Add files';
      return null;
    },
    getBoundingClientRect: () => ({ width: 40, height: 40 }),
    click: () => {},
  };
  const composer = {
    querySelectorAll: () => [uploadBtn],
    contains: (node) => node === input,
  };
  const context = {
    window,
    document,
    composer,
    input,
    HTMLInputElement,
  };
  cdp = {
    calls,
    emit(eventName, params) {
      const fn = listeners.get(eventName);
      if (fn) {
        listeners.delete(eventName);
        fn(params);
      }
    },
    call: async (method, params = {}) => {
      calls.push({ method, params });
      if (method === 'Page.enable' || method === 'DOM.enable') return {};
      if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
      if (method === 'Runtime.evaluate' && params.returnByValue === false) {
        return { result: { objectId: 'composer-obj-1' } };
      }
      if (
        method === 'Runtime.evaluate'
        && String(params.expression).includes('delete window.__ask_bridge_upload_token')
      ) {
        vm.runInNewContext(params.expression, context);
        return {};
      }
      if (
        method === 'Runtime.evaluate'
        && String(params.expression).includes('__ask_bridge_pre_menus_v1')
      ) {
        step2Attempts += 1;
        if (!menuVisible && step2Attempts > menuHiddenStep2Attempts) {
          menuVisible = true;
        }
        const value = vm.runInNewContext(params.expression, context);
        if (value && value.clicked === true) {
          cdp.emit('Page.fileChooserOpened', {
            frameId: 'main-frame-1',
            backendNodeId: 777,
          });
        }
        return { result: { value } };
      }
      if (method === 'Runtime.evaluate') return { result: { value: true } };
      if (method === 'DOM.describeNode' && params.objectId === 'composer-obj-1') {
        return { node: { nodeType: 1, nodeName: 'RICH-TEXTAREA', children: [] } };
      }
      if (method === 'DOM.describeNode' && params.backendNodeId === 777) {
        return {
          node: {
            nodeType: 1,
            nodeName: 'INPUT',
            attributes: ['type', 'file', 'accept', 'image/*'],
          },
        };
      }
      if (method === 'DOM.resolveNode' && params.backendNodeId === 777) {
        return { object: { objectId: 'input-obj-777' } };
      }
      if (
        method === 'Runtime.callFunctionOn'
        && String(params.functionDeclaration).includes('__ask_bridge_pre_menus_v1')
      ) {
        const value = vm.runInNewContext(
          `(${params.functionDeclaration}).call(composer)`,
          context,
        );
        return { result: { value } };
      }
      if (
        method === 'Runtime.callFunctionOn'
        && String(params.functionDeclaration).includes('isShadowWithin')
      ) {
        const value = vm.runInNewContext(
          `(${params.functionDeclaration}).call(composer, input)`,
          context,
        );
        return { result: { value } };
      }
      if (method === 'Page.setInterceptFileChooserDialog') return {};
      if (method === 'DOM.setFileInputFiles') return {};
      throw new Error(`unexpected CDP call ${method}`);
    },
    onceEvent: (eventName) => new Promise((resolve) => {
      listeners.set(eventName, resolve);
    }),
  };
  return {
    context,
    cdp,
    uploadBtn,
    getStep2Attempts: () => step2Attempts,
    isMenuVisible: () => menuVisible,
  };
};

test('isGeminiPageTarget strictly requires type=page and https://gemini.google.com origin', () => {
  const helpers = loadGeminiUploadHelpers();
  assert.equal(helpers.isGeminiPageTarget({ type: 'page', url: 'https://gemini.google.com/app' }), true);
  assert.equal(helpers.isGeminiPageTarget({ type: 'page', url: 'https://gemini.google.com/app/abc123' }), true);
  assert.equal(helpers.isGeminiPageTarget({ type: 'iframe', url: 'https://gemini.google.com/app' }), false);
  assert.equal(helpers.isGeminiPageTarget({ type: 'page', url: 'https://chatgpt.com/' }), false);
  assert.equal(helpers.isGeminiPageTarget({ type: 'page', url: 'https://evil.gemini.google.com/app' }), false);
  assert.equal(helpers.isGeminiPageTarget({ type: 'page', url: 'http://gemini.google.com/app' }), false);
});

test('selectUniqueMatchedTarget rejects 0 or >1 matched targets without writing', async () => {
  const helpers = loadGeminiUploadHelpers();
  const pages = [
    { id: '1', type: 'page', url: 'https://gemini.google.com/app' },
    { id: '2', type: 'page', url: 'https://gemini.google.com/app/xyz' },
  ];
  await assert.rejects(
    helpers.selectUniqueMatchedTarget(pages, async () => false),
    /Owned Gemini page was not unique/,
  );
  await assert.rejects(
    helpers.selectUniqueMatchedTarget(pages, async () => true),
    /Owned Gemini page was not unique/,
  );
  const chosen = await helpers.selectUniqueMatchedTarget(pages, async (p) => p.id === '2');
  assert.equal(chosen.id, '2');
});

test('persistent input inside composer subtree and Shadow DOM is discovered and injected directly', async () => {
  const helpers = loadGeminiUploadHelpers();
  const cdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate') {
      if (params && params.returnByValue === false) {
        return { result: { objectId: 'composer-obj-1' } };
      }
      return { result: { value: { ok: true } } };
    }
    if (method === 'DOM.describeNode' && params && params.objectId === 'composer-obj-1') {
      return {
        node: {
          nodeType: 1,
          nodeName: 'INPUT-AREA-V2',
          shadowRoots: [
            {
              nodeType: 11,
              children: [
                {
                  nodeType: 1,
                  nodeName: 'INPUT',
                  attributes: ['type', 'file', 'accept', 'image/*'],
                  backendNodeId: 777,
                },
              ],
            },
          ],
        },
      };
    }
    if (method === 'DOM.resolveNode' && params && params.backendNodeId === 777) {
      return { object: { objectId: 'input-obj-777' } };
    }
    if (method === 'Runtime.callFunctionOn') return { result: { value: true } };
    if (method === 'DOM.setFileInputFiles') return {};
    throw new Error(`unexpected CDP call ${method}`);
  });

  const res = await helpers.uploadToGeminiPage(cdp, '/tmp/s01.png', 'image');
  assert.equal(res.mechanism, 'persistent_input');
  const setCall = cdp.calls.find((c) => c.method === 'DOM.setFileInputFiles');
  assert.deepEqual(JSON.parse(JSON.stringify(setCall.params)), {
    backendNodeId: 777,
    files: ['/tmp/s01.png'],
  });
});

test('ambiguous persistent file inputs fail closed instead of guessing', async () => {
  const helpers = loadGeminiUploadHelpers();
  const cdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate') {
      if (params && params.returnByValue === false) {
        return { result: { objectId: 'composer-obj-1' } };
      }
      return { result: { value: { ok: true } } };
    }
    if (method === 'DOM.describeNode' && params && params.objectId === 'composer-obj-1') {
      return {
        node: {
          nodeType: 1,
          nodeName: 'FORM',
          children: [
            { nodeType: 1, nodeName: 'INPUT', attributes: ['type', 'file'], backendNodeId: 10 },
            { nodeType: 1, nodeName: 'INPUT', attributes: ['type', 'file'], backendNodeId: 11 },
          ],
        },
      };
    }
    if (method === 'DOM.resolveNode') return { object: { objectId: `input-obj-${params.backendNodeId}` } };
    if (method === 'Runtime.callFunctionOn') return { result: { value: true } };
    throw new Error(`unexpected CDP call ${method}`);
  });

  await assert.rejects(
    helpers.uploadToGeminiPage(cdp, '/tmp/s01.png', 'image'),
    /Ambiguous file input elements/,
  );
  assert.equal(cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
});

test('dynamic file chooser validates frameId/node/accept/scope and cleans up in finally on failure', async () => {
  const helpers = loadGeminiUploadHelpers();
  const cdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate') {
      if (params && params.returnByValue === false) {
        return { result: { objectId: 'composer-obj-1' } };
      }
      return { result: { value: { ok: true } } };
    }
    if (method === 'DOM.describeNode' && params && params.objectId === 'composer-obj-1') {
      return { node: { nodeType: 1, nodeName: 'FORM', children: [] } };
    }
    if (method === 'DOM.describeNode' && params && params.backendNodeId === 909) {
      return { node: { nodeName: 'INPUT', attributes: ['type', 'file', 'accept', '.md,.pdf'] } };
    }
    if (method === 'DOM.resolveNode' && params && params.backendNodeId === 909) {
      return { object: { objectId: 'chooser-input-909' } };
    }
    if (method === 'Runtime.callFunctionOn') return { result: { value: { ok: true } } };
    if (method === 'Page.setInterceptFileChooserDialog') return {};
    if (method === 'DOM.setFileInputFiles') return {};
    throw new Error(`unexpected CDP call ${method}`);
  });

  const result = await helpers.uploadToGeminiPage(cdp, '/tmp/doc.md', 'document', {
    triggerFn: async () => {
      const interceptIdx = cdp.calls.findIndex(
        (c) => c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === true,
      );
      assert.ok(interceptIdx >= 0);
      cdp.emit('Page.fileChooserOpened', { frameId: 'main-frame-1', backendNodeId: 909 });
    },
  });
  assert.equal(result.mechanism, 'dynamic_file_chooser');
  assert.equal(
    cdp.calls.some((c) => c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === false),
    true,
  );
  assert.equal(
    cdp.calls.some((c) => c.method === 'Runtime.evaluate' && String(c.params.expression).includes('delete window.__ask_bridge_upload_token')),
    true,
  );

  // Also verify wrong frameId is rejected without calling setFileInputFiles and still cleans up.
  const wrongFrameCdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate') {
      if (params && params.returnByValue === false) {
        return { result: { objectId: 'composer-obj-1' } };
      }
      return { result: { value: { ok: true } } };
    }
    if (method === 'DOM.describeNode' && params && params.objectId === 'composer-obj-1') {
      return { node: { nodeType: 1, nodeName: 'FORM', children: [] } };
    }
    if (method === 'Page.setInterceptFileChooserDialog') return {};
    throw new Error(`unexpected CDP call ${method}`);
  });

  await assert.rejects(
    helpers.uploadToGeminiPage(wrongFrameCdp, '/tmp/doc.md', 'document', {
      triggerFn: async () => {
        wrongFrameCdp.emit('Page.fileChooserOpened', { frameId: 'evil-subframe', backendNodeId: 909 });
      },
    }),
    /frameId mismatch/,
  );
  assert.equal(wrongFrameCdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
  assert.equal(
    wrongFrameCdp.calls.some((c) => c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === false),
    true,
  );
  assert.equal(
    wrongFrameCdp.calls.some((c) => c.method === 'Runtime.evaluate' && String(c.params.expression).includes('delete window.__ask_bridge_upload_token')),
    true,
  );
});

test('V2-R2: persistent wrong-type input fails closed without entering chooser, Step 2 click=false aborts cleanly, and Shadow DOM piercing checks ownerDocument', async () => {
  const helpers = loadGeminiUploadHelpers();
  const doc = { nodeType: 9 };
  const composerNode = { ownerDocument: doc };
  const shadowRootNode = { ownerDocument: doc, host: composerNode, parentNode: null };
  const shadowInput = { ownerDocument: doc, parentNode: shadowRootNode };
  const iframeDoc = { nodeType: 9 };
  const iframeInput = { ownerDocument: iframeDoc, parentNode: shadowRootNode };

  assert.equal(helpers.isWithinContainerShadowPiercing(composerNode, shadowInput, doc), true);
  assert.equal(helpers.isWithinContainerShadowPiercing(composerNode, iframeInput, doc), false);

  // Persistent input accept mismatch (image/* only) when uploading document MUST fail closed and NEVER intercept fileChooser.
  const wrongAcceptCdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate' && params.returnByValue === false) return { result: { objectId: 'composer-obj-1' } };
    if (method === 'Runtime.evaluate') return { result: { value: true } };
    if (method === 'DOM.describeNode' && params.objectId === 'composer-obj-1') {
      return { node: { nodeType: 1, nodeName: 'FORM', children: [{ nodeType: 1, nodeName: 'INPUT', attributes: ['type', 'file', 'accept', 'image/*'], backendNodeId: 505 }] } };
    }
    if (method === 'DOM.resolveNode') return { object: { objectId: 'input-obj-505' } };
    if (method === 'Runtime.callFunctionOn') return { result: { value: true } };
    throw new Error(`unexpected ${method}`);
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(wrongAcceptCdp, '/tmp/report.md', 'document'),
    /does not accept uploadKind/,
  );
  assert.equal(
    wrongAcceptCdp.calls.some((c) => c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === true),
    false,
  );
  assert.equal(wrongAcceptCdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);

  // Step 2 click returning false with stray dialog chooser event MUST NOT call DOM.setFileInputFiles.
  const step2FalseCdp = makeFakeCdp((method, params) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate' && params.returnByValue === false) return { result: { objectId: 'composer-obj-1' } };
    if (method === 'DOM.describeNode' && params.objectId === 'composer-obj-1') {
      return { node: { nodeType: 1, nodeName: 'FORM', children: [] } };
    }
    if (method === 'Page.setInterceptFileChooserDialog') return {};
    if (method === 'Runtime.callFunctionOn') return { result: { value: { clicked: true } } };
    if (method === 'Runtime.evaluate') {
      if (String(params.expression).includes('delete window.__ask_bridge_upload_token')) return {};
      // Stray unrelated dialog emits chooser even though Step 2 returns clicked: false!
      step2FalseCdp.emit('Page.fileChooserOpened', { frameId: 'main-frame-1', backendNodeId: 999 });
      return { result: { value: false } };
    }
    throw new Error(`unexpected ${method}`);
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(step2FalseCdp, '/tmp/report.md', 'document', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /menu upload item click failed/,
  );
  assert.equal(step2FalseCdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
});

test('V3-R1: inputAcceptsKind handles .png/extensions accurately, composer locks inner container over outer form, and ambiguous ARIA menus fail closed', async () => {
  const helpers = loadGeminiUploadHelpers();

  // 1. Extension and MIME matching.
  assert.equal(helpers.inputAcceptsKind('.png', 'image'), true);
  assert.equal(helpers.inputAcceptsKind('.png', 'document'), false);
  assert.equal(helpers.inputAcceptsKind('.jpg,.webp', 'image'), true);
  assert.equal(helpers.inputAcceptsKind('.jpg,.webp', 'document'), false);
  assert.equal(helpers.inputAcceptsKind('.pdf,.md', 'document'), true);
  assert.equal(helpers.inputAcceptsKind('.pdf,.md', 'image'), false);
  assert.equal(helpers.inputAcceptsKind('image/*', 'image'), true);
  assert.equal(helpers.inputAcceptsKind('image/*', 'document'), false);
  assert.equal(helpers.inputAcceptsKind('*/*', 'image'), true);
  assert.equal(helpers.inputAcceptsKind('*/*', 'document'), true);

  // 2. Nested form: outer <form> has unrelated <input type="file">, inner rich-textarea has none -> resolves inner container!
  const expr = helpers.buildResolveComposerContextExpression('tok-nested');
  const innerTextarea = {
    tagName: 'RICH-TEXTAREA',
    matches: (sel) => sel === 'rich-textarea',
    closest(sel) {
      if (sel === 'rich-textarea') return innerTextarea;
      if (sel === 'form') return outerForm;
      return null;
    },
    contains: () => false,
  };
  const outerForm = {
    tagName: 'FORM',
    closest: () => null,
    contains: (el) => el === innerTextarea || el === textbox,
  };
  const textbox = {
    tagName: 'DIV',
    closest: (sel) => innerTextarea.closest(sel),
    contains: () => false,
    getBoundingClientRect: () => ({ width: 300, height: 48 }),
  };
  const resolvedContainer = vm.runInNewContext(expr, {
    window: {
      location: { origin: helpers.GEMINI_ORIGIN },
      __ask_bridge_upload_token: 'tok-nested',
      getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
    },
    document: {
      body: { tagName: 'BODY' },
      documentElement: { tagName: 'HTML' },
      querySelectorAll: (sel) => (sel.includes('textbox') ? [textbox] : []),
    },
  });
  assert.equal(resolvedContainer, innerTextarea);

  // 3. Real Step 1 -> Step 2: two distinct ARIA targets fail closed.
  const ambiguous = makeAriaStepHarness({
    ariaControls: 'menu-a',
    ariaOwns: 'menu-b',
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(ambiguous.cdp, '/tmp/s01.png', 'image', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /ambiguous_aria_menu_targets/,
  );
  assert.equal(
    ambiguous.cdp.calls.filter((c) => c.method === 'Runtime.callFunctionOn'
      && String(c.params.functionDeclaration).includes('__ask_bridge_pre_menus_v1')).length,
    1,
  );
  assert.equal(
    ambiguous.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'),
    false,
  );

  // 4. The same ARIA target reached through both attributes is deduplicated as one menu.
  const unique = makeAriaStepHarness({
    ariaControls: 'menu-a',
    ariaOwns: 'menu-a',
  });
  const result = await helpers.uploadToGeminiPage(unique.cdp, '/tmp/s01.png', 'image', {
    setTimeoutFn: (fn) => setTimeout(fn, 1),
  });
  assert.equal(result.mechanism, 'dynamic_file_chooser');
  assert.equal(
    unique.cdp.calls.filter((c) => c.method === 'Runtime.callFunctionOn'
      && String(c.params.functionDeclaration).includes('__ask_bridge_pre_menus_v1')).length,
    1,
  );
  assert.equal(
    unique.cdp.calls.filter((c) => c.method === 'DOM.setFileInputFiles').length,
    1,
  );
});

const HIDDEN_UPLOADER_SELECTOR = '.hidden-uploader';

// Mirrors the live Gemini DOM once 「上傳與工具」 -> 「上傳檔案」 lazily mounts the
// menu-owned uploader shell inside <input-area-v2>.
const HIDDEN_UPLOADER_FILE_INPUTS = [
  { backendNodeId: 801, accept: '.pdf,.md,.docx', extraAttributes: ['class', 'hidden-file-input'] },
  { backendNodeId: 802, accept: '.txt,.csv,.json', extraAttributes: ['class', 'hidden-file-input'] },
  { backendNodeId: 803, accept: 'image/*,video/*' },
  { backendNodeId: 804, accept: '', extraAttributes: ['name', 'Filedata'] },
];

const makeHiddenUploaderComposerHarness = ({
  genuineInputs = [],
  hiddenUploaderInputs = HIDDEN_UPLOADER_FILE_INPUTS,
  uploaderShell = 'shadow',
  chooserAccept = 'image/*',
  chooserBackendNodeId = 900,
} = {}) => {
  const calls = [];
  const listeners = new Map();
  const doc = { nodeType: 9 };
  const composerEl = { ownerDocument: doc, parentNode: null, host: null, matches: () => false };
  const simplifiedInputMenu = {
    ownerDocument: doc,
    parentNode: composerEl,
    host: null,
    matches: () => false,
  };
  const shadowRoot = {
    ownerDocument: doc,
    parentNode: null,
    host: simplifiedInputMenu,
    matches: () => false,
  };
  const hiddenUploader = {
    ownerDocument: doc,
    parentNode: uploaderShell === 'shadow' ? shadowRoot : simplifiedInputMenu,
    host: null,
    matches: (selector) => selector === HIDDEN_UPLOADER_SELECTOR,
  };
  const elementsById = new Map();

  const buildTreeInputs = (specs, parentNode) => specs.map((spec) => {
    const el = {
      ownerDocument: doc,
      parentNode,
      host: null,
      matches: () => false,
    };
    elementsById.set(`input-obj-${spec.backendNodeId}`, el);
    return {
      nodeType: 1,
      nodeName: 'INPUT',
      attributes: ['type', 'file', 'accept', spec.accept, ...(spec.extraAttributes || [])],
      backendNodeId: spec.backendNodeId,
    };
  });

  const composerChildren = buildTreeInputs(genuineInputs, composerEl);
  if (hiddenUploaderInputs.length > 0) {
    const inputNodes = buildTreeInputs(
      hiddenUploaderInputs,
      uploaderShell === 'none' ? simplifiedInputMenu : hiddenUploader,
    );
    if (uploaderShell === 'none') {
      composerChildren.push({
        nodeType: 1,
        nodeName: 'SIMPLIFIED-INPUT-MENU',
        children: inputNodes,
      });
    } else {
      const uploaderNode = {
        nodeType: 1,
        nodeName: 'DIV',
        attributes: ['class', 'hidden-uploader', 'aria-hidden', 'true'],
        children: inputNodes,
      };
      composerChildren.push({
        nodeType: 1,
        nodeName: 'SIMPLIFIED-INPUT-MENU',
        ...(uploaderShell === 'shadow'
          ? { shadowRoots: [{ nodeType: 11, children: [uploaderNode] }] }
          : { children: [uploaderNode] }),
      });
    }
  }

  const cdp = {
    calls,
    emit(eventName, params) {
      const fn = listeners.get(eventName);
      if (fn) {
        listeners.delete(eventName);
        fn(params);
      }
    },
    call: async (method, params = {}) => {
      calls.push({ method, params });
      if (method === 'Page.enable' || method === 'DOM.enable') return {};
      if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
      if (method === 'Runtime.evaluate') {
        if (params.returnByValue === false) return { result: { objectId: 'composer-obj-1' } };
        const expression = String(params.expression);
        if (expression.includes('delete window.__ask_bridge_upload_token')) return {};
        if (expression.includes('__ask_bridge_pre_menus_v1')) {
          cdp.emit('Page.fileChooserOpened', {
            frameId: 'main-frame-1',
            backendNodeId: chooserBackendNodeId,
          });
          return { result: { value: { clicked: true } } };
        }
        return { result: { value: true } };
      }
      if (method === 'DOM.describeNode' && params.objectId === 'composer-obj-1') {
        return { node: { nodeType: 1, nodeName: 'INPUT-AREA-V2', children: composerChildren } };
      }
      if (method === 'DOM.describeNode' && params.backendNodeId === chooserBackendNodeId) {
        return { node: { nodeName: 'INPUT', attributes: ['type', 'file', 'accept', chooserAccept] } };
      }
      if (method === 'DOM.resolveNode' && params.backendNodeId === chooserBackendNodeId) {
        return { object: { objectId: 'chooser-input-900' } };
      }
      if (method === 'DOM.resolveNode') {
        return { object: { objectId: `input-obj-${params.backendNodeId}` } };
      }
      if (method === 'Runtime.callFunctionOn') {
        const declaration = String(params.functionDeclaration);
        if (declaration.includes('__ask_bridge_pre_menus_v1')) {
          return { result: { value: { clicked: true } } };
        }
        if (declaration.includes('__ask_bridge_opened_menu_v1')) {
          return { result: { value: { ok: true } } };
        }
        if (declaration.includes('isShadowWithin')) {
          const element = elementsById.get(params.arguments[0].objectId);
          const value = vm.runInNewContext(
            `(${params.functionDeclaration}).call(composerEl, element)`,
            { window: { document: doc }, composerEl, element },
          );
          return { result: { value } };
        }
      }
      if (method === 'Page.setInterceptFileChooserDialog') return {};
      if (method === 'DOM.setFileInputFiles') return {};
      throw new Error(`unexpected CDP call ${method}`);
    },
    onceEvent: (eventName) => new Promise((resolve) => {
      listeners.set(eventName, resolve);
    }),
  };

  return { cdp, hiddenUploader, shadowRoot, simplifiedInputMenu, elementsById };
};

test('V4-R1: menu-owned .hidden-uploader file inputs are ignored by Phase 1 and upload through the verified chooser', async () => {
  const helpers = loadGeminiUploadHelpers();
  const hiddenIds = HIDDEN_UPLOADER_FILE_INPUTS.map((input) => input.backendNodeId);
  const cases = [
    { uploadKind: 'document', filePath: '/tmp/report.md', chooserAccept: '.pdf,.md,.docx,.txt' },
    { uploadKind: 'image', filePath: '/tmp/s01.png', chooserAccept: 'image/*' },
  ];

  for (const { uploadKind, filePath, chooserAccept } of cases) {
    const harness = makeHiddenUploaderComposerHarness({ chooserAccept });
    const result = await helpers.uploadToGeminiPage(harness.cdp, filePath, uploadKind, {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    });

    assert.equal(result.mechanism, 'dynamic_file_chooser', uploadKind);
    assert.equal(result.status, 'uploaded:cdp-chooser', uploadKind);

    // Phase 1 still inspected every menu-owned input ...
    const phase1Resolved = harness.cdp.calls.filter((c) => (
      c.method === 'DOM.resolveNode' && hiddenIds.includes(c.params.backendNodeId)
    ));
    assert.equal(phase1Resolved.length, hiddenIds.length, uploadKind);
    const phase1Checks = harness.cdp.calls.filter((c) => (
      c.method === 'Runtime.callFunctionOn'
      && String(c.params.functionDeclaration).includes('isShadowWithin')
      && !String(c.params.functionDeclaration).includes('__ask_bridge_opened_menu_v1')
    ));
    assert.equal(phase1Checks.length, hiddenIds.length, uploadKind);

    // ... but never wrote the attachment into any of them.
    const writes = harness.cdp.calls.filter((c) => c.method === 'DOM.setFileInputFiles');
    assert.equal(writes.length, 1, uploadKind);
    assert.equal(writes[0].params.backendNodeId, 900, uploadKind);
    assert.deepEqual([...writes[0].params.files], [filePath], uploadKind);
    assert.equal(
      harness.cdp.calls.some((c) => (
        c.method === 'DOM.setFileInputFiles' && hiddenIds.includes(c.params.backendNodeId)
      )),
      false,
      uploadKind,
    );

    // Phase 2 ran with a real user gesture on both the trigger click and the menu item click.
    const step1 = harness.cdp.calls.find((c) => (
      c.method === 'Runtime.callFunctionOn'
      && String(c.params.functionDeclaration).includes('__ask_bridge_pre_menus_v1')
    ));
    assert.ok(step1, uploadKind);
    assert.equal(step1.params.userGesture, true, uploadKind);

    const step2 = harness.cdp.calls.filter((c) => (
      c.method === 'Runtime.evaluate'
      && String(c.params.expression).includes('__ask_bridge_pre_menus_v1')
      && !String(c.params.expression).includes('delete window.__ask_bridge_upload_token')
    ));
    assert.equal(step2.length, 1, uploadKind);
    assert.equal(step2[0].params.userGesture, true, uploadKind);
  }
});

test('V4-R2: Step 2 retries while the upload menu mounts asynchronously instead of failing on the first tick', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeAriaStepHarness({ ariaControls: 'menu-a', menuHiddenStep2Attempts: 1 });
  const delays = [];

  const result = await helpers.uploadToGeminiPage(harness.cdp, '/tmp/s01.png', 'image', {
    setTimeoutFn: (fn, ms) => {
      delays.push(ms);
      return setTimeout(fn, 1);
    },
  });

  assert.equal(result.mechanism, 'dynamic_file_chooser');
  const step2Calls = harness.cdp.calls.filter((c) => (
    c.method === 'Runtime.evaluate'
    && String(c.params.expression).includes('__ask_bridge_pre_menus_v1')
    && !String(c.params.expression).includes('delete window.__ask_bridge_upload_token')
  ));
  assert.equal(step2Calls.length, 2);
  assert.equal(step2Calls.every((c) => c.params.userGesture === true), true);
  assert.equal(harness.getStep2Attempts(), 2);
  assert.equal(harness.isMenuVisible(), true);
  assert.ok(delays.includes(100), `expected a 100ms poll delay, got ${JSON.stringify(delays)}`);
  assert.equal(
    harness.cdp.calls.filter((c) => c.method === 'DOM.setFileInputFiles').length,
    1,
  );
});

test('V4-R3: hidden-uploader exclusion never loosens genuine ambiguity, accept mismatch, or direct persistent injection', async () => {
  const helpers = loadGeminiUploadHelpers();

  assert.equal(helpers.GEMINI_MENU_HIDDEN_UPLOADER_SELECTOR, HIDDEN_UPLOADER_SELECTOR);
  assert.equal(typeof helpers.isMenuOwnedHiddenUploaderInput, 'function');
  assert.equal(helpers.isMenuOwnedHiddenUploaderInput({}), false);
  assert.equal(helpers.isMenuOwnedHiddenUploaderInput(null), false);

  // Genuine ambiguity is still rejected even while the menu shell is mounted.
  const ambiguous = makeHiddenUploaderComposerHarness({
    genuineInputs: [
      { backendNodeId: 811, accept: '.pdf,.md' },
      { backendNodeId: 812, accept: '' },
    ],
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(ambiguous.cdp, '/tmp/report.md', 'document', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /Ambiguous file input elements found inside Gemini composer/,
  );
  assert.equal(ambiguous.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
  assert.equal(
    ambiguous.cdp.calls.some((c) => (
      c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === true
    )),
    false,
  );

  // Genuine accept mismatch still fails closed before any chooser interception.
  const mismatch = makeHiddenUploaderComposerHarness({
    genuineInputs: [{ backendNodeId: 813, accept: 'image/*' }],
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(mismatch.cdp, '/tmp/report.md', 'document', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /does not accept uploadKind/,
  );
  assert.equal(mismatch.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
  assert.equal(
    mismatch.cdp.calls.some((c) => (
      c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === true
    )),
    false,
  );

  // A genuine standalone persistent composer input still takes the direct injection path.
  const persistent = makeHiddenUploaderComposerHarness({
    genuineInputs: [{ backendNodeId: 814, accept: '.pdf,.md' }],
  });
  const direct = await helpers.uploadToGeminiPage(persistent.cdp, '/tmp/report.md', 'document', {
    setTimeoutFn: (fn) => setTimeout(fn, 1),
  });
  assert.equal(direct.mechanism, 'persistent_input');
  const directWrites = persistent.cdp.calls.filter((c) => c.method === 'DOM.setFileInputFiles');
  assert.equal(directWrites.length, 1);
  assert.equal(directWrites[0].params.backendNodeId, 814);
  assert.equal(
    persistent.cdp.calls.some((c) => (
      c.method === 'Page.setInterceptFileChooserDialog' && c.params.enabled === true
    )),
    false,
  );
});

test('V4-R4: the .hidden-uploader exclusion pierces shadow roots but never matches simplified-input-menu alone', async () => {
  const helpers = loadGeminiUploadHelpers();
  assert.equal(helpers.GEMINI_MENU_HIDDEN_UPLOADER_SELECTOR, '.hidden-uploader');

  const doc = {};
  const composer = { ownerDocument: doc, parentNode: null, host: null, matches: () => false };
  const menu = { ownerDocument: doc, parentNode: composer, host: null, matches: () => false };
  const shadowRoot = { ownerDocument: doc, parentNode: null, host: menu, matches: () => false };
  const uploader = {
    ownerDocument: doc,
    parentNode: shadowRoot,
    host: null,
    matches: (selector) => selector === HIDDEN_UPLOADER_SELECTOR,
  };
  const shadowNestedInput = { ownerDocument: doc, parentNode: uploader, host: null, matches: () => false };
  const menuDirectInput = { ownerDocument: doc, parentNode: menu, host: null, matches: () => false };

  assert.equal(helpers.isMenuOwnedHiddenUploaderInput(shadowNestedInput), true);
  assert.equal(helpers.isMenuOwnedHiddenUploaderInput(menuDirectInput), false);
  assert.equal(helpers.isMenuOwnedHiddenUploaderInput(null), false);

  // Behavior: a shadow-nested .hidden-uploader input is ignored by Phase 1 ...
  const shadowed = makeHiddenUploaderComposerHarness({ uploaderShell: 'shadow' });
  const shadowedResult = await helpers.uploadToGeminiPage(shadowed.cdp, '/tmp/s01.png', 'image', {
    setTimeoutFn: (fn) => setTimeout(fn, 1),
  });
  assert.equal(shadowedResult.mechanism, 'dynamic_file_chooser');

  // ... while inputs merely living inside <simplified-input-menu> (no .hidden-uploader)
  // stay Phase 1 candidates and keep the genuine ambiguity fail-closed.
  const menuDirect = makeHiddenUploaderComposerHarness({
    uploaderShell: 'none',
    hiddenUploaderInputs: [
      { backendNodeId: 821, accept: '.pdf,.md' },
      { backendNodeId: 822, accept: '.txt' },
    ],
  });
  await assert.rejects(
    helpers.uploadToGeminiPage(menuDirect.cdp, '/tmp/report.md', 'document', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /Ambiguous file input elements found inside Gemini composer/,
  );
  assert.equal(menuDirect.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
});

test('V4-R5: ambiguous menu targets fail fast after exactly one Step 2 evaluation', async () => {
  const helpers = loadGeminiUploadHelpers();
  const isStep2 = (call) => (
    call.method === 'Runtime.evaluate'
    && String(call.params.expression).includes('__ask_bridge_pre_menus_v1')
    && !String(call.params.expression).includes('delete window.__ask_bridge_upload_token')
  );

  const ambiguousItems = makeAriaStepHarness({ ariaControls: 'menu-a', ambiguousMenuItems: true });
  await assert.rejects(
    helpers.uploadToGeminiPage(ambiguousItems.cdp, '/tmp/s01.png', 'image', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /ambiguous_menu_upload_items/,
  );
  assert.equal(ambiguousItems.cdp.calls.filter(isStep2).length, 1);
  assert.equal(ambiguousItems.getStep2Attempts(), 1);
  assert.equal(ambiguousItems.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);

  const ambiguousAria = makeAriaStepHarness({ ariaControls: 'menu-a', ariaOwns: 'menu-b' });
  await assert.rejects(
    helpers.uploadToGeminiPage(ambiguousAria.cdp, '/tmp/s01.png', 'image', {
      setTimeoutFn: (fn) => setTimeout(fn, 1),
    }),
    /ambiguous_aria_menu_targets/,
  );
  assert.equal(ambiguousAria.cdp.calls.filter(isStep2).length, 1);
  assert.equal(ambiguousAria.getStep2Attempts(), 1);
  assert.equal(ambiguousAria.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
});

test('V4-R6: a chooser opened during the inter-poll sleep is rejected as premature', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeAriaStepHarness({ ariaControls: 'menu-a', menuHiddenStep2Attempts: 999 });
  let injected = false;

  await assert.rejects(
    helpers.uploadToGeminiPage(harness.cdp, '/tmp/s01.png', 'image', {
      setTimeoutFn: (fn, ms) => {
        if (ms === 100 && !injected) {
          injected = true;
          return setTimeout(() => {
            // Stray dialog chooser while the poll is sleeping between attempts.
            harness.cdp.emit('Page.fileChooserOpened', {
              frameId: 'main-frame-1',
              backendNodeId: 777,
            });
            fn();
          }, 1);
        }
        return setTimeout(fn, 1);
      },
    }),
    /fired before upload click dispatch/,
  );

  assert.equal(injected, true);
  assert.equal(harness.getStep2Attempts(), 1);
  assert.equal(
    harness.cdp.calls.filter((c) => (
      c.method === 'Runtime.evaluate'
      && String(c.params.expression).includes('__ask_bridge_pre_menus_v1')
      && !String(c.params.expression).includes('delete window.__ask_bridge_upload_token')
    )).length,
    1,
  );
  assert.equal(harness.cdp.calls.some((c) => c.method === 'DOM.setFileInputFiles'), false);
});

// R5-U: canonical attachment settle / focus emulation contracts.

const SETTLE_PROBE_MARKER = 'attachment_settle_snapshot_v1';
const SETTLE_VISIBLE_STYLE = { display: 'block', visibility: 'visible', opacity: '1' };

const matchSettleSelector = (el, part) => {
  if (!part) return false;
  if (part === '*') return true;
  if (part.startsWith('.')) {
    return String(el.className || '').split(/\s+/).includes(part.slice(1));
  }
  const attrMatch = /^\[([^\]=~^$*|]+)\s*([*^$~|]?=)\s*["']?([^"'\]]+)["']?\s*\]$/.exec(part);
  if (attrMatch) {
    const [, name, operator, value] = attrMatch;
    const actual = String(typeof el.getAttribute === 'function' ? (el.getAttribute(name) || '') : '');
    if (operator === '*=') return actual.includes(value);
    if (operator === '^=') return actual.startsWith(value);
    if (operator === '$=') return actual.endsWith(value);
    if (operator === '~=') return actual.split(/\s+/).includes(value);
    return actual === value;
  }
  return String(el.tagName || '').toUpperCase() === String(part).toUpperCase();
};

const makeSettleNode = ({
  tag = 'DIV',
  classes = [],
  attrs = {},
  text = '',
  children = [],
  img = null,
  style = null,
} = {}) => {
  const node = {
    tagName: String(tag).toUpperCase(),
    className: classes.join(' '),
    _ownText: String(text || ''),
    childNodes: [],
    children,
    parentElement: null,
    isConnected: true,
    __style: style || SETTLE_VISIBLE_STYLE,
    get innerText() {
      if (this.__style && this.__style.display === 'none') return '';
      const childText = (this.children || []).map((child) => String(child.innerText || '')).filter(Boolean).join(' ');
      return [this._ownText, childText].filter(Boolean).join(' ').trim();
    },
    set innerText(value) { this._ownText = String(value || ''); },
    get textContent() {
      const childText = (this.children || []).map((child) => String(child.textContent || '')).join('');
      return `${this._ownText}${childText}`;
    },
    set textContent(value) { this._ownText = String(value || ''); },
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? String(attrs[name]) : '';
    },
    matches(selectorText) {
      return String(selectorText || '')
        .split(',')
        .some((part) => matchSettleSelector(node, part.trim()));
    },
    querySelectorAll(selectorText) {
      const parts = String(selectorText || '').split(',').map((part) => part.trim()).filter(Boolean);
      const found = [];
      const walk = (parent) => {
        for (const child of parent.children || []) {
          if (parts.some((part) => matchSettleSelector(child, part))) found.push(child);
          walk(child);
        }
      };
      walk(node);
      return found;
    },
    contains(other) {
      let cur = other;
      while (cur) {
        if (cur === node) return true;
        cur = cur.parentElement;
      }
      return false;
    },
    getBoundingClientRect() {
      return { width: 112, height: 112 };
    },
  };
  if (img) {
    node.complete = img.complete === true;
    node.naturalWidth = Number(img.naturalWidth || 0);
    node.naturalHeight = Number(img.naturalHeight || 0);
  }
  for (const child of children) child.parentElement = node;
  return node;
};

const makeSettleImage = (loaded = true) => makeSettleNode({
  tag: 'IMG',
  img: {
    complete: loaded === true,
    naturalWidth: loaded ? 100 : 0,
    naturalHeight: loaded ? 100 : 0,
  },
});

const makeSettleImageCard = (loaded = true) => {
  const media = makeSettleNode({
    tag: 'GEM-MEDIA-ATTACHMENT',
    classes: ['gem-attachment'],
    children: [makeSettleImage(loaded)],
  });
  const container = makeSettleNode({
    tag: 'DIV',
    classes: ['file-preview-container'],
    children: [media],
  });
  return makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [container],
  });
};

const makeSettleDocumentCard = (text = 'source.md') => {
  const textNode = makeSettleNode({
    tag: 'SPAN',
    classes: ['gem-attachment-text'],
    text,
  });
  const container = makeSettleNode({
    tag: 'DIV',
    classes: ['file-preview-container'],
    children: [textNode],
  });
  return makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [container],
  });
};

const makeEmulationHarness = (options = {}) => {
  const {
    emulationError = null,
    disableError = null,
    snapshots = [
      { ok: true, detached: false, cardCount: 0, busy: false, allReady: false },
      { ok: true, detached: false, cardCount: 1, busy: true, allReady: false },
      { ok: true, detached: false, cardCount: 1, busy: false, allReady: false },
      { ok: true, detached: false, cardCount: 1, busy: false, allReady: true },
      { ok: true, detached: false, cardCount: 1, busy: false, allReady: true },
    ],
    triggerError = null,
    inputAccept = '',
    chooserFrameId = 'main-frame-1',
  } = options;
  const probeValue = Object.prototype.hasOwnProperty.call(options, 'probeValue')
    ? options.probeValue
    : { available: true, visible: true, focused: true };
  let snapshotIndex = 0;
  let emulationEnabled = false;
  const cdp = makeFakeCdp((method, params = {}) => {
    if (method === 'Page.enable' || method === 'DOM.enable') return {};
    if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main-frame-1' } } };
    if (method === 'Runtime.evaluate') {
      if (params.returnByValue === false) return { result: { objectId: 'composer-obj-1' } };
      const expression = String(params.expression || '');
      if (expression.includes('visibilityState') || expression.includes('hasFocus')) {
        return { result: { value: probeValue } };
      }
      return {};
    }
    if (method === 'Emulation.setFocusEmulationEnabled') {
      if (params.enabled === true) {
        if (emulationError) throw emulationError;
        emulationEnabled = true;
        return {};
      }
      if (disableError) throw disableError;
      emulationEnabled = false;
      return {};
    }
    if (method === 'DOM.describeNode' && params.objectId === 'composer-obj-1') {
      return { node: { nodeType: 1, nodeName: 'FORM', children: [] } };
    }
    if (method === 'DOM.describeNode' && params.backendNodeId === 777) {
      return {
        node: {
          nodeType: 1,
          nodeName: 'INPUT',
          attributes: ['type', 'file', 'accept', inputAccept],
        },
      };
    }
    if (method === 'DOM.resolveNode' && params.backendNodeId === 777) {
      return { object: { objectId: 'input-obj-777' } };
    }
    if (method === 'Runtime.callFunctionOn') {
      const fn = String(params.functionDeclaration || '');
      if (fn.includes(SETTLE_PROBE_MARKER)) {
        const probeRoot = makeSettleNode({
          tag: 'FORM',
          children: [makeSettleDocumentCard('source.md')],
        });
        let probeValue;
        try {
          const probeFn = vm.runInNewContext(`(${fn})`, {
            window: { getComputedStyle: (el) => (el && el.__style) || SETTLE_VISIBLE_STYLE },
          });
          probeValue = probeFn.call(probeRoot);
        } catch (error) {
          throw new Error(`serialized settle probe failed: ${error.message}`);
        }
        if (!probeValue || probeValue.ok !== true || probeValue.cardCount !== 1 || probeValue.allReady !== true) {
          throw new Error(`serialized settle probe returned invalid snapshot: ${JSON.stringify(probeValue)}`);
        }
        const item = snapshots[Math.min(snapshotIndex, snapshots.length - 1)];
        snapshotIndex += 1;
        if (item === 'throw') throw new Error('settle probe failed');
        return { result: { value: item } };
      }
      if (fn.includes('isShadowWithin')) return { result: { value: { ok: true } } };
      return { result: { value: true } };
    }
    if (method === 'Page.setInterceptFileChooserDialog') return {};
    if (method === 'DOM.setFileInputFiles') return {};
    throw new Error(`unexpected CDP call ${method}`);
  });
  return {
    cdp,
    getSnapshotIndex: () => snapshotIndex,
    isEmulationEnabled: () => emulationEnabled,
    triggerFn: async ({ cdp: activeCdp }) => {
      if (triggerError) throw triggerError;
      activeCdp.emit('Page.fileChooserOpened', {
        frameId: chooserFrameId,
        backendNodeId: 777,
      });
    },
  };
};

const uploadWithEmulationHarness = (helpers, harness, options = {}) => helpers.uploadToGeminiPage(
  harness.cdp,
  '/tmp/r5-attachment.png',
  'image',
  {
    triggerFn: harness.triggerFn,
    previewSettleMs: 1000,
    previewPollIntervalMs: 100,
    ...options,
  },
);

const callHas = (cdp, method, predicate = () => true) => cdp.calls.some((call) => call.method === method && predicate(call));

const makeSettleCdp = (snapshots) => {
  const calls = [];
  let index = 0;
  return {
    calls,
    async call(method, params = {}) {
      calls.push({ method, params });
      if (method !== 'Runtime.callFunctionOn') throw new Error(`unexpected ${method}`);
      const item = snapshots[Math.min(index, snapshots.length - 1)];
      index += 1;
      if (item === 'throw') throw new Error('probe failed');
      return { result: { value: item } };
    },
    getIndex: () => index,
  };
};

const makeFakeClock = () => {
  let now = 0;
  return {
    nowFn: () => now,
    timerFn: (resolve, ms) => { now += ms; queueMicrotask(resolve); },
    getNow: () => now,
  };
};

const settleSnapshot = (cardCount, { busy = false, allReady = false } = {}) => ({
  ok: true,
  detached: false,
  cardCount,
  busy,
  allReady,
});

// Direct probe tests: canonical cards and readiness semantics.
test('S1: canonical attachment cards dedupe nested preview layers', () => {
  const helpers = loadGeminiUploadHelpers();
  const media = makeSettleNode({
    tag: 'GEM-MEDIA-ATTACHMENT',
    classes: ['gem-attachment'],
    children: [makeSettleImage(true)],
  });
  const container = makeSettleNode({
    tag: 'DIV',
    classes: ['file-preview-container'],
    children: [media],
  });
  const preview = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [container],
  });
  const root = makeSettleNode({ tag: 'FORM', children: [preview] });
  const snapshot = helpers.geminiAttachmentSettleSnapshot.call(root);
  assert.equal(snapshot.ok, true);
  assert.equal(snapshot.cardCount, 1);
  assert.equal(snapshot.busy, false);
  assert.equal(snapshot.allReady, true);
});

test('S2: fallback canonical cards use only outermost file-preview-container/gem-media-attachment', () => {
  const helpers = loadGeminiUploadHelpers();
  const imageContainer = makeSettleNode({
    tag: 'DIV',
    classes: ['file-preview-container'],
    children: [makeSettleNode({
      tag: 'GEM-MEDIA-ATTACHMENT',
      classes: ['gem-attachment'],
      children: [makeSettleImage(true)],
    })],
  });
  const docContainer = makeSettleNode({
    tag: 'DIV',
    classes: ['file-preview-container'],
    children: [makeSettleNode({
      tag: 'SPAN',
      classes: ['gem-attachment-text'],
      text: 'source.md',
    })],
  });
  const root = makeSettleNode({ tag: 'FORM', children: [imageContainer, docContainer] });
  const snapshot = helpers.geminiAttachmentSettleSnapshot.call(root);
  assert.equal(snapshot.cardCount, 2);
  assert.equal(snapshot.allReady, true);
});

test('S3: image readiness needs a new loaded attachment image; icon/old image cannot cover it', () => {
  const helpers = loadGeminiUploadHelpers();
  const oldCard = makeSettleImageCard(true);
  const newCard = makeSettleImageCard(false);
  const root = makeSettleNode({ tag: 'FORM', children: [oldCard, newCard] });
  const before = helpers.geminiAttachmentSettleSnapshot.call(root);
  assert.equal(before.cardCount, 2);
  assert.equal(before.allReady, false);

  const newImg = newCard.querySelectorAll('img')[0];
  newImg.complete = true;
  newImg.naturalWidth = 100;
  newImg.naturalHeight = 100;
  const after = helpers.geminiAttachmentSettleSnapshot.call(root);
  assert.equal(after.allReady, true);

  const icon = makeSettleNode({ tag: 'IMG', img: { complete: false, naturalWidth: 0, naturalHeight: 0 } });
  const iconWrap = makeSettleNode({ tag: 'GEM-ICON', children: [icon] });
  const docCard = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [makeSettleNode({
      tag: 'DIV',
      classes: ['file-preview-container'],
      children: [iconWrap, makeSettleNode({ tag: 'SPAN', classes: ['gem-attachment-text'], text: 'source.md' })],
    })],
  });
  const iconRoot = makeSettleNode({ tag: 'FORM', children: [docCard] });
  const iconSnapshot = helpers.geminiAttachmentSettleSnapshot.call(iconRoot);
  assert.equal(iconSnapshot.cardCount, 1);
  assert.equal(iconSnapshot.allReady, true);
});

test('S4: document readiness requires visible filename text and ignores remove/uploading text', () => {
  const helpers = loadGeminiUploadHelpers();
  const emptyCard = makeSettleDocumentCard('');
  const emptyRoot = makeSettleNode({ tag: 'FORM', children: [emptyCard] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(emptyRoot).allReady, false);

  const readyRoot = makeSettleNode({ tag: 'FORM', children: [makeSettleDocumentCard('source.md')] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(readyRoot).allReady, true);

  const uploadingRoot = makeSettleNode({ tag: 'FORM', children: [makeSettleDocumentCard('正在上傳')] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(uploadingRoot).allReady, false);

  const removeOnly = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [makeSettleNode({
      tag: 'DIV',
      classes: ['file-preview-container'],
      children: [makeSettleNode({ tag: 'BUTTON', text: '移除' })],
    })],
  });
  const removeRoot = makeSettleNode({ tag: 'FORM', children: [removeOnly] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(removeRoot).allReady, false);

  // Hidden filename: innerText is empty while textContent still carries the name.
  const hiddenFilename = makeSettleNode({
    tag: 'SPAN',
    classes: ['gem-attachment-text'],
    text: 'source.md',
    style: { display: 'none', visibility: 'visible', opacity: '1' },
  });
  const hiddenCard = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [makeSettleNode({
      tag: 'DIV',
      classes: ['file-preview-container'],
      children: [hiddenFilename],
    })],
  });
  const hiddenRoot = makeSettleNode({ tag: 'FORM', children: [hiddenCard] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(hiddenRoot).allReady, false);

  // A remove button carrying filename-like text must never become content.
  const filenameButton = makeSettleNode({ tag: 'BUTTON', text: 'source.md' });
  const buttonCard = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [makeSettleNode({
      tag: 'DIV',
      classes: ['file-preview-container'],
      children: [filenameButton],
    })],
  });
  const buttonRoot = makeSettleNode({ tag: 'FORM', children: [buttonCard] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(buttonRoot).allReady, false);

  // A ready card plus a still-empty card is not all-ready.
  const mixedRoot = makeSettleNode({
    tag: 'FORM',
    children: [makeSettleDocumentCard('source.md'), makeSettleDocumentCard('')],
  });
  const mixed = helpers.geminiAttachmentSettleSnapshot.call(mixedRoot);
  assert.equal(mixed.cardCount, 2);
  assert.equal(mixed.allReady, false);

  // A real visible filename still wins when a remove button is also present.
  const withRemove = makeSettleNode({
    tag: 'UPLOADER-FILE-PREVIEW',
    classes: ['file-preview-chip'],
    children: [makeSettleNode({
      tag: 'DIV',
      classes: ['file-preview-container'],
      children: [
        makeSettleNode({ tag: 'SPAN', classes: ['gem-attachment-text'], text: 'source.md' }),
        makeSettleNode({ tag: 'BUTTON', text: '移除 source.md' }),
      ],
    })],
  });
  const withRemoveRoot = makeSettleNode({ tag: 'FORM', children: [withRemove] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(withRemoveRoot).allReady, true);
});

test('S5: busy indicators and detached roots are reported', () => {
  const helpers = loadGeminiUploadHelpers();
  const spinner = makeSettleNode({ tag: 'MAT-PROGRESS-SPINNER' });
  const root = makeSettleNode({ tag: 'FORM', children: [makeSettleDocumentCard('source.md'), spinner] });
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(root).busy, true);

  spinner.__style = { display: 'none', visibility: 'visible', opacity: '1' };
  assert.equal(helpers.geminiAttachmentSettleSnapshot.call(root).busy, false);

  root.isConnected = false;
  const detached = helpers.geminiAttachmentSettleSnapshot.call(root);
  assert.equal(detached.ok, false);
  assert.equal(detached.detached, true);
});

test('B1: serialized settle probe executes through real V8 Runtime.callFunctionOn', async () => {
  const helpers = loadGeminiUploadHelpers();
  const root = makeSettleNode({
    tag: 'FORM',
    children: [makeSettleDocumentCard('source.md')],
  });
  const session = new inspector.Session();
  const previousWindow = globalThis.window;
  const previousRoot = globalThis.__r5InspectorRoot;
  session.connect();
  const post = (method, params) => new Promise((resolve, reject) => {
    session.post(method, params, (error, result) => {
      if (error) reject(error);
      else resolve(result);
    });
  });
  try {
    globalThis.__r5InspectorRoot = root;
    globalThis.window = {
      getComputedStyle: (el) => (el && el.__style) || SETTLE_VISIBLE_STYLE,
    };
    const evaluated = await post('Runtime.evaluate', {
      expression: 'globalThis.__r5InspectorRoot',
      returnByValue: false,
    });
    const objectId = evaluated && evaluated.result && evaluated.result.objectId;
    assert.ok(objectId, 'inspector root objectId');
    const called = await post('Runtime.callFunctionOn', {
      objectId,
      functionDeclaration: helpers.geminiAttachmentSettleSnapshot.toString(),
      returnByValue: true,
    });
    assert.equal(called.exceptionDetails, undefined);
    const value = called.result && called.result.value;
    assert.equal(value.ok, true);
    assert.equal(value.cardCount, 1);
    assert.equal(value.allReady, true);

    // Regression control: the former immediate-execution form must be rejected.
    const buggy = await post('Runtime.callFunctionOn', {
      objectId,
      functionDeclaration: `(${helpers.geminiAttachmentSettleSnapshot.toString()}).call(this)`,
      returnByValue: true,
    });
    assert.ok(buggy.exceptionDetails, 'old .call(this) form must fail on a real objectId');
  } finally {
    if (previousWindow === undefined) delete globalThis.window;
    else globalThis.window = previousWindow;
    if (previousRoot === undefined) delete globalThis.__r5InspectorRoot;
    else globalThis.__r5InspectorRoot = previousRoot;
    session.disconnect();
  }
});

// Direct bounded-settle tests with a controlled clock.
test('S6: settle needs two consecutive ready samples; busy/empty previews cannot return early', async () => {
  const helpers = loadGeminiUploadHelpers();
  const clock = makeFakeClock();
  const cdp = makeSettleCdp([
    settleSnapshot(1, { busy: true }),
    settleSnapshot(1),
    settleSnapshot(1, { allReady: true }),
    settleSnapshot(1, { allReady: true }),
  ]);
  const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 0, {
    timerFn: clock.timerFn,
    nowFn: clock.nowFn,
    pollMs: 100,
    previewSettleMs: 1000,
  });
  assert.equal(settled, true);
  assert.equal(cdp.getIndex(), 4);
  assert.equal(clock.getNow(), 300);
});

test('S7: old ready card plus new empty card cannot pass until every visible card is ready', async () => {
  const helpers = loadGeminiUploadHelpers();
  const clock = makeFakeClock();
  const cdp = makeSettleCdp([
    settleSnapshot(2),
    settleSnapshot(2),
    settleSnapshot(2, { allReady: true }),
    settleSnapshot(2, { allReady: true }),
  ]);
  const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 1, {
    timerFn: clock.timerFn,
    nowFn: clock.nowFn,
    pollMs: 100,
    previewSettleMs: 1000,
  });
  assert.equal(settled, true);
  assert.equal(cdp.getIndex(), 4);
});

test('S8: busy/detached/probe failure resets the two-sample streak', async () => {
  const helpers = loadGeminiUploadHelpers();
  for (const interruption of [{ ok: false, detached: true }, settleSnapshot(1, { busy: true }), 'throw']) {
    const clock = makeFakeClock();
    const cdp = makeSettleCdp([
      settleSnapshot(1, { allReady: true }),
      interruption,
      settleSnapshot(1, { allReady: true }),
      settleSnapshot(1, { allReady: true }),
    ]);
    const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 0, {
      timerFn: clock.timerFn,
      nowFn: clock.nowFn,
      pollMs: 100,
      previewSettleMs: 1000,
    });
    assert.equal(settled, true);
    assert.equal(cdp.getIndex(), 4, JSON.stringify(interruption));
  }
});

test('S9: remaining deadline clamps settle and timeout emits bounded stderr', async () => {
  const warnings = [];
  const helpers = loadGeminiUploadHelpers({
    stderr: { write: (chunk) => { warnings.push(String(chunk)); return true; } },
  });
  const clock = makeFakeClock();
  const cdp = makeSettleCdp([settleSnapshot(1, { busy: true })]);
  const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 0, {
    timerFn: clock.timerFn,
    nowFn: clock.nowFn,
    pollMs: 100,
    previewSettleMs: 8000,
    deadlineMs: 1200,
  });
  assert.equal(settled, false);
  assert.equal(clock.getNow(), 200);
  assert.equal(cdp.getIndex(), 2);
  assert.equal(warnings.length, 1);
  assert.ok(warnings[0].includes('settle timed out'));
  assert.ok(warnings[0].length <= 200);
  assert.equal(warnings[0].includes('/tmp/r5-attachment.png'), false);
});

test('S10: zero remaining deadline skips settle and still warns without throwing', async () => {
  const warnings = [];
  const helpers = loadGeminiUploadHelpers({
    stderr: { write: (chunk) => { warnings.push(String(chunk)); return true; } },
  });
  const clock = makeFakeClock();
  const cdp = makeSettleCdp([settleSnapshot(1, { allReady: true })]);
  const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 0, {
    timerFn: clock.timerFn,
    nowFn: clock.nowFn,
    pollMs: 100,
    previewSettleMs: 8000,
    deadlineMs: 500,
  });
  assert.equal(settled, false);
  assert.equal(cdp.getIndex(), 0);
  assert.equal(warnings.length, 1);
  assert.ok(warnings[0].includes('settle timed out'));
});

test('S11: a probe that crosses the settle deadline cannot return settled', async () => {
  const warnings = [];
  const helpers = loadGeminiUploadHelpers({
    stderr: { write: (chunk) => { warnings.push(String(chunk)); return true; } },
  });
  let now = 0;
  let calls = 0;
  const cdp = {
    async call(method) {
      assert.equal(method, 'Runtime.callFunctionOn');
      calls += 1;
      if (calls === 1) {
        now += 50;
        return { result: { value: settleSnapshot(1, { allReady: true }) } };
      }
      now += 250;
      return { result: { value: settleSnapshot(1, { allReady: true }) } };
    },
  };
  const settled = await helpers.waitForAttachmentSettled(cdp, 'obj', 0, {
    timerFn: (resolve, ms) => { now += ms; queueMicrotask(resolve); },
    nowFn: () => now,
    pollMs: 100,
    previewSettleMs: 200,
  });
  assert.equal(settled, false);
  assert.equal(calls, 2);
  assert.equal(now, 400);
  assert.equal(warnings.length, 1);
  assert.ok(warnings[0].includes('settle timed out'));
  assert.ok(warnings[0].length <= 200);
});

// Integration tests through the real uploadToGeminiPage state machine.
test('U1: foreground page settles but never enables focus emulation', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeEmulationHarness({ probeValue: { available: true, visible: true, focused: true } });
  const started = Date.now();
  const result = await uploadWithEmulationHarness(helpers, harness);
  assert.equal(result.mechanism, 'dynamic_file_chooser');
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.equal(callHas(harness.cdp, 'Emulation.setFocusEmulationEnabled'), false);
  assert.equal(harness.getSnapshotIndex(), 5);
  assert.ok(Date.now() - started >= 250);
});

test('U2: background page enables emulation, waits for settle, and disables it in finally', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeEmulationHarness({ probeValue: { available: true, visible: false, focused: false } });
  const result = await uploadWithEmulationHarness(helpers, harness);
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.equal(harness.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === true).length, 1);
  assert.equal(harness.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === false).length, 1);
  const enableIndex = harness.cdp.calls.findIndex((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === true);
  const setIndex = harness.cdp.calls.findIndex((call) => call.method === 'DOM.setFileInputFiles');
  assert.ok(enableIndex >= 0 && setIndex > enableIndex);
  assert.equal(harness.getSnapshotIndex(), 5);
  assert.equal(harness.isEmulationEnabled(), false);
});

test('U3: background failure still cleans emulation, intercept, and window globals', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: true },
    triggerError: new Error('trigger failed for U3'),
  });
  await assert.rejects(uploadWithEmulationHarness(helpers, harness), /trigger failed for U3/);
  assert.equal(callHas(harness.cdp, 'DOM.setFileInputFiles'), false);
  assert.equal(harness.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === true).length, 1);
  assert.equal(harness.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === false).length, 1);
  assert.equal(callHas(harness.cdp, 'Page.setInterceptFileChooserDialog', (call) => call.params.enabled === false), true);
  assert.equal(callHas(harness.cdp, 'Runtime.evaluate', (call) => String(call.params.expression || '').includes('delete window.__ask_bridge_upload_token')), true);
});

test('U4: background emulation enable failure skips settle and warns once', async () => {
  const warnings = [];
  const helpers = loadGeminiUploadHelpers({
    stderr: { write: (chunk) => { warnings.push(String(chunk)); return true; } },
  });
  const harness = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: false },
    emulationError: new Error('x'.repeat(520)),
  });
  const result = await uploadWithEmulationHarness(helpers, harness);
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.equal(harness.getSnapshotIndex(), 0);
  assert.equal(harness.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === false).length, 0);
  assert.equal(warnings.length, 1);
  assert.ok(warnings[0].includes('Gemini focus emulation unavailable'));
  assert.ok(warnings[0].includes('x'.repeat(200)));
  assert.equal(warnings[0].includes('x'.repeat(201)), false);
  assert.ok(warnings[0].length <= 240);
});

test('U5: fake DOM/unknown probe skips emulation and settle without hanging', async () => {
  const helpers = loadGeminiUploadHelpers();
  for (const probeValue of [{ ok: true }, undefined, true, null]) {
    const harness = makeEmulationHarness({ probeValue, snapshots: [] });
    const started = Date.now();
    const result = await uploadWithEmulationHarness(helpers, harness, { previewSettleMs: 8000 });
    assert.equal(result.status, 'uploaded:cdp-chooser');
    assert.equal(callHas(harness.cdp, 'Emulation.setFocusEmulationEnabled'), false);
    assert.equal(harness.getSnapshotIndex(), 0, JSON.stringify(probeValue));
    assert.ok(Date.now() - started < 1500, JSON.stringify(probeValue));
  }
});

test('U6: upload waits through busy/empty snapshots before returning', async () => {
  const helpers = loadGeminiUploadHelpers();
  const harness = makeEmulationHarness({ probeValue: { available: true, visible: false, focused: false } });
  const started = Date.now();
  const result = await uploadWithEmulationHarness(helpers, harness);
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.equal(harness.getSnapshotIndex(), 5);
  assert.ok(Date.now() - started >= 250);
});

test('U7: settle timeout still returns uploaded status, warns, and does not throw', async () => {
  const warnings = [];
  const helpers = loadGeminiUploadHelpers({
    stderr: { write: (chunk) => { warnings.push(String(chunk)); return true; } },
  });
  const harness = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: false },
    snapshots: [
      settleSnapshot(0),
      settleSnapshot(1, { busy: true }),
      settleSnapshot(1, { busy: true }),
      settleSnapshot(1, { busy: true }),
    ],
  });
  const started = Date.now();
  const result = await uploadWithEmulationHarness(helpers, harness, { previewSettleMs: 250, previewPollIntervalMs: 100 });
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.ok(harness.getSnapshotIndex() >= 3);
  assert.ok(Date.now() - started >= 200);
  assert.ok(warnings.some((line) => line.includes('settle timed out')));
  assert.equal(warnings.join('').includes('/tmp/r5-attachment.png'), false);
});

test('U8: foreground settles without emulation; enable-failure background does not settle', async () => {
  const helpers = loadGeminiUploadHelpers();
  const foreground = makeEmulationHarness({ probeValue: { available: true, visible: true, focused: true } });
  await uploadWithEmulationHarness(helpers, foreground);
  assert.equal(callHas(foreground.cdp, 'Emulation.setFocusEmulationEnabled'), false);
  assert.equal(foreground.getSnapshotIndex(), 5);

  const enableFailed = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: false },
    emulationError: new Error('disabled for U8'),
  });
  await uploadWithEmulationHarness(helpers, enableFailed);
  assert.equal(enableFailed.getSnapshotIndex(), 0);
});

test('U9: upload source has no synthetic nudge or foreground-stealing calls', () => {
  const source = readFileSync(join(repoRoot, 'src', 'gemini_upload.js'), 'utf8');
  assert.equal(source.includes('FocusEvent'), false);
  assert.equal(source.includes('MouseEvent'), false);
  assert.equal(source.includes('xapfileselectortrigger'), false);
  assert.equal(source.includes('bringToFront'), false);
  assert.equal(source.includes('activateTarget'), false);
});

test('U10: success/failure cleanup always disables intercept and deletes globals; disable failure is swallowed', async () => {
  const helpers = loadGeminiUploadHelpers();
  const success = makeEmulationHarness({ probeValue: { available: true, visible: false, focused: false } });
  await uploadWithEmulationHarness(helpers, success);
  assert.equal(callHas(success.cdp, 'Page.setInterceptFileChooserDialog', (call) => call.params.enabled === false), true);
  assert.equal(callHas(success.cdp, 'Runtime.evaluate', (call) => String(call.params.expression || '').includes('delete window.__ask_bridge_upload_token')), true);
  assert.equal(success.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === false).length, 1);

  const disableFailed = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: false },
    disableError: new Error('disable failed for U10'),
  });
  const result = await uploadWithEmulationHarness(helpers, disableFailed);
  assert.equal(result.status, 'uploaded:cdp-chooser');
  assert.equal(callHas(disableFailed.cdp, 'Runtime.evaluate', (call) => String(call.params.expression || '').includes('delete window.__ask_bridge_upload_token')), true);

  const failedUpload = makeEmulationHarness({
    probeValue: { available: true, visible: false, focused: false },
    triggerError: new Error('cleanup failure for U10'),
  });
  await assert.rejects(uploadWithEmulationHarness(helpers, failedUpload), /cleanup failure for U10/);
  assert.equal(failedUpload.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === true).length, 1);
  assert.equal(failedUpload.cdp.calls.filter((call) => call.method === 'Emulation.setFocusEmulationEnabled' && call.params.enabled === false).length, 1);
  assert.equal(callHas(failedUpload.cdp, 'Page.setInterceptFileChooserDialog', (call) => call.params.enabled === false), true);
  assert.equal(callHas(failedUpload.cdp, 'Runtime.evaluate', (call) => String(call.params.expression || '').includes('delete window.__ask_bridge_upload_token')), true);
});
