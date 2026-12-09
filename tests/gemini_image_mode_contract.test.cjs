const test = require('node:test');
const assert = require('node:assert/strict');

const {
    ensureImageToolSelected,
    verifyImageToolSelected,
} = require('../src/gemini_image_mode.js');

function makeHarness({
    selected = false,
    checked = false,
    disabledItem = false,
    disabledChip = false,
    itemCount = 1,
    triggerCount = 1,
    composerCount = 1,
    icon = true,
    otherMenuOpen = false,
    hideChipAfterClick = false,
} = {}) {
    let menuOpen = false;
    let triggerClicks = 0;
    let itemClicks = 0;
    let currentSelected = selected;
    let currentChecked = checked || selected;

    const iconNode = { getAttribute: () => 'image_create' };
    const makeElement = ({ role = '', label = '', text = '', disabled = false, checkedState = null, onClick = null } = {}) => ({
        innerText: text,
        textContent: text,
        disabled,
        hasAttribute(name) { return name === 'disabled' && disabled; },
        getAttribute(name) {
            if (name === 'role') return role;
            if (name === 'aria-label') return label;
            if (name === 'aria-disabled') return disabled ? 'true' : 'false';
            if (name === 'aria-checked') return checkedState ? 'true' : 'false';
            return '';
        },
        querySelector(selector) {
            return icon && selector.includes('image_create') ? iconNode : null;
        },
        matches(selector) { return selector === 'input-area-v2'; },
        click() { if (onClick) onClick(); },
    });

    const triggers = Array.from({ length: triggerCount }, () => {
        const trigger = makeElement({
            role: 'button',
            label: '上傳與工具',
            onClick() { triggerClicks += 1; menuOpen = !menuOpen; },
        });
        const baseGetAttribute = trigger.getAttribute;
        trigger.getAttribute = (name) => name === 'aria-expanded'
            ? (menuOpen ? 'true' : 'false')
            : baseGetAttribute(name);
        return trigger;
    });
    const items = Array.from({ length: itemCount }, () => makeElement({
        role: 'menuitemcheckbox',
        label: '建立圖像',
        text: '建立圖像',
        disabled: disabledItem,
        checkedState: currentChecked,
        onClick() {
            itemClicks += 1;
            currentChecked = !currentChecked;
            currentSelected = currentChecked;
        },
    }));
    const chip = () => makeElement({
        role: 'button',
        label: '取消選取「圖片」',
        text: '圖片',
        disabled: disabledChip,
    });
    const composer = makeElement({ role: 'input-area-v2' });
    composer.querySelectorAll = (selector) => {
        if (selector === 'button, [role="button"]') {
            return [...triggers, ...(currentSelected && !hideChipAfterClick ? [chip()] : [])];
        }
        return [];
    };
    const doc = {
        querySelectorAll(selector) {
            if (selector === 'input-area-v2') return Array.from({ length: composerCount }, () => composer);
            if (selector === '[role="menuitemcheckbox"]') return menuOpen ? items : [];
            if (selector === 'gem-menu[role="menu"], [role="menu"][aria-label]') return menuOpen || otherMenuOpen ? [{}] : [];
            return [];
        },
    };
    return {
        doc,
        get triggerClicks() { return triggerClicks; },
        get itemClicks() { return itemClicks; },
        get menuOpen() { return menuOpen; },
        setSelected(value) { currentSelected = value; currentChecked = value; },
    };
}

const options = { isVisible: () => true, sleep: async () => {}, timeoutMs: 10, pollIntervalMs: 1 };

test('image tool is enabled once and verified in composer; menu is closed afterward', async () => {
    const h = makeHarness();
    const result = await ensureImageToolSelected(h.doc, options);
    assert.deepEqual(result, { ok: true, status: 'selected_and_read_back' });
    assert.equal(h.triggerClicks, 2);
    assert.equal(h.itemClicks, 1);
    assert.deepEqual(verifyImageToolSelected(h.doc, options), { ok: true, selected: true });
});

test('already selected image tool passes without toggling', async () => {
    const h = makeHarness({ selected: true });
    const result = await ensureImageToolSelected(h.doc, options);
    assert.deepEqual(result, { ok: true, status: 'already_selected' });
    assert.equal(h.triggerClicks, 0);
    assert.equal(h.itemClicks, 0);
});

test('already selected tool does not toggle its trigger to close an unrelated open menu', async () => {
    const h = makeHarness({ selected: true, otherMenuOpen: true });
    const result = await ensureImageToolSelected(h.doc, options);
    assert.deepEqual(result, { ok: true, status: 'already_selected' });
    assert.equal(h.triggerClicks, 0);
});

test('missing, ambiguous, disabled, and semantically mismatched image items fail closed', async () => {
    const missing = makeHarness({ itemCount: 0 });
    assert.match((await ensureImageToolSelected(missing.doc, options)).reason, /menu_item_missing/);
    assert.equal(missing.itemClicks, 0);

    const ambiguous = makeHarness({ itemCount: 2 });
    assert.equal((await ensureImageToolSelected(ambiguous.doc, options)).reason, 'ambiguous_image_tool_menu_item');
    assert.equal(ambiguous.itemClicks, 0);

    const disabled = makeHarness({ disabledItem: true });
    assert.equal((await ensureImageToolSelected(disabled.doc, options)).reason, 'image_tool_menu_item_disabled');
    assert.equal(disabled.itemClicks, 0);

    const wrongIcon = makeHarness({ icon: false });
    assert.equal((await ensureImageToolSelected(wrongIcon.doc, options)).reason, 'image_tool_menu_item_missing');
    assert.equal(wrongIcon.itemClicks, 0);
});

test('missing or ambiguous composer and trigger never open a menu', async () => {
    const missingComposer = makeHarness({ composerCount: 0 });
    assert.equal((await ensureImageToolSelected(missingComposer.doc, options)).reason, 'gemini_composer_missing');
    assert.equal(missingComposer.triggerClicks, 0);

    const ambiguousComposer = makeHarness({ composerCount: 2 });
    assert.equal((await ensureImageToolSelected(ambiguousComposer.doc, options)).reason, 'ambiguous_gemini_composer');
    assert.equal(ambiguousComposer.triggerClicks, 0);

    const ambiguousTrigger = makeHarness({ triggerCount: 2 });
    assert.equal((await ensureImageToolSelected(ambiguousTrigger.doc, options)).reason, 'ambiguous_uploads_and_tools_trigger');
    assert.equal(ambiguousTrigger.triggerClicks, 0);
});

test('checked menu item is never toggled and still requires composer chip readback', async () => {
    const h = makeHarness({ checked: true });
    const result = await ensureImageToolSelected(h.doc, options);
    assert.equal(result.reason, 'checked_image_tool_missing_composer_readback');
    assert.equal(h.itemClicks, 0);
});

test('failed post-selection chip readback closes the uploads menu before returning', async () => {
    const h = makeHarness({ hideChipAfterClick: true });
    const result = await ensureImageToolSelected(h.doc, options);
    assert.deepEqual(result, { ok: false, reason: 'image_tool_selection_readback_failed' });
    assert.equal(h.itemClicks, 1);
    assert.equal(h.triggerClicks, 2);
    assert.equal(h.menuOpen, false);
});

test('post-upload readback fails when chip disappears or is disabled', () => {
    const h = makeHarness({ selected: true });
    assert.deepEqual(verifyImageToolSelected(h.doc, options), { ok: true, selected: true });
    h.setSelected(false);
    assert.equal(verifyImageToolSelected(h.doc, options).reason, 'image_tool_not_selected');

    const disabled = makeHarness({ selected: true, disabledChip: true });
    assert.equal(verifyImageToolSelected(disabled.doc, options).reason, 'image_tool_not_selected');
});
