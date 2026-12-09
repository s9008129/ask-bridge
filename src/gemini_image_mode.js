// Gemini's image-generation tool is a checkable item in the composer
// "Uploads and tools" menu. Keep selection idempotent and verify the live
// composer chip instead of inferring state from prompt text or the menu alone.

const IMAGE_TOOL_LABELS = new Set([
    '建立圖像',
    '建立圖片',
    'create image',
    'create images',
]);

const UPLOADS_AND_TOOLS_LABELS = new Set([
    '上傳與工具',
    '上傳和工具',
    'uploads and tools',
    'tools and uploads',
]);

const IMAGE_CHIP_ARIA_LABELS = new Set([
    '取消選取「圖片」',
    '取消選取「圖像」',
    '移除圖片工具',
    '移除圖像工具',
    'deselect "images"',
    'deselect "image"',
    'remove image tool',
    'remove images tool',
]);

function normalizeLabel(value) {
    return String(value || '').normalize('NFC').replace(/\s+/gu, ' ').trim().toLowerCase();
}

function defaultVisible(el) {
    if (!el || el.hidden) return false;
    if (typeof window !== 'undefined' && window.getComputedStyle && el.getBoundingClientRect) {
        const style = window.getComputedStyle(el);
        const rect = el.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden'
            && style.opacity !== '0' && rect.width > 0 && rect.height > 0;
    }
    return true;
}

function hasImageCreateIcon(el) {
    if (!el || typeof el.querySelector !== 'function') return false;
    try {
        return Boolean(el.querySelector('[data-mat-icon-name="image_create"], [fonticon="image_create"]'));
    } catch (_) {
        return false;
    }
}

function isDisabled(el) {
    return Boolean(el && (el.disabled
        || (typeof el.hasAttribute === 'function' && el.hasAttribute('disabled'))
        || (typeof el.getAttribute === 'function' && el.getAttribute('aria-disabled') === 'true')));
}

function elementLabels(el) {
    if (!el) return [];
    const aria = typeof el.getAttribute === 'function' ? el.getAttribute('aria-label') : '';
    return [aria, el.innerText, el.textContent].filter(Boolean).map(normalizeLabel);
}

function isImageToolItem(el) {
    if (!el || typeof el.getAttribute !== 'function') return false;
    if (el.getAttribute('role') !== 'menuitemcheckbox' || !hasImageCreateIcon(el)) return false;
    return elementLabels(el).some((label) => IMAGE_TOOL_LABELS.has(label));
}

function queryAll(root, selector) {
    if (!root || typeof root.querySelectorAll !== 'function') return [];
    try { return Array.from(root.querySelectorAll(selector)); } catch (_) { return []; }
}

function visibleComposerRoots(doc, isVisible = defaultVisible) {
    return queryAll(doc, 'input-area-v2').filter(isVisible);
}

function selectedImageChips(composerRoot, isVisible = defaultVisible) {
    return queryAll(composerRoot, 'button, [role="button"]').filter((button) => {
        if (!isVisible(button) || isDisabled(button) || !hasImageCreateIcon(button)) return false;
        return elementLabels(button).some((label) => IMAGE_CHIP_ARIA_LABELS.has(label));
    });
}

function inspectSelectedImageTool(composerRoot, isVisible = defaultVisible) {
    const chips = selectedImageChips(composerRoot, isVisible);
    if (chips.length === 1) return { ok: true, selected: true };
    if (chips.length > 1) return { ok: false, reason: 'ambiguous_selected_image_chip' };
    return { ok: false, reason: 'image_tool_not_selected' };
}

function findTrigger(composerRoot, isVisible = defaultVisible) {
    const candidates = queryAll(composerRoot, 'button, [role="button"]').filter((button) => (
        isVisible(button)
        && elementLabels(button).some((label) => UPLOADS_AND_TOOLS_LABELS.has(label))
    ));
    if (candidates.length !== 1) {
        return { error: candidates.length ? 'ambiguous_uploads_and_tools_trigger' : 'uploads_and_tools_trigger_missing' };
    }
    if (isDisabled(candidates[0])) return { error: 'uploads_and_tools_trigger_disabled' };
    return { trigger: candidates[0] };
}

function findImageToolItems(doc, isVisible = defaultVisible) {
    return queryAll(doc, '[role="menuitemcheckbox"]').filter((item) => isVisible(item) && isImageToolItem(item));
}

function isTriggerMenuOpen(trigger) {
    return Boolean(trigger && trigger.getAttribute('aria-expanded') === 'true');
}

async function closeUploadsMenu(trigger, { sleep, timeoutMs, pollIntervalMs }) {
    if (isTriggerMenuOpen(trigger)) trigger.click();
    return Boolean(await waitFor(
        () => !isTriggerMenuOpen(trigger),
        { sleep, timeoutMs, pollIntervalMs },
    ));
}

async function waitFor(predicate, { sleep, timeoutMs, pollIntervalMs }) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() <= deadline) {
        const result = predicate();
        if (result) return result;
        await sleep(pollIntervalMs);
    }
    return null;
}

function verifyImageToolSelected(doc, options = {}) {
    const isVisible = options.isVisible || defaultVisible;
    const isComposerRoot = doc && typeof doc.matches === 'function'
        && doc.matches('input-area-v2') && isVisible(doc);
    const roots = isComposerRoot ? [doc] : visibleComposerRoots(doc, isVisible);
    if (roots.length !== 1) {
        return { ok: false, reason: roots.length ? 'ambiguous_gemini_composer' : 'gemini_composer_missing' };
    }
    return inspectSelectedImageTool(roots[0], isVisible);
}

async function ensureImageToolSelected(doc, options = {}) {
    const isVisible = options.isVisible || defaultVisible;
    const sleep = options.sleep || ((ms) => new Promise((resolve) => setTimeout(resolve, ms)));
    const timeoutMs = Number.isFinite(options.timeoutMs) ? options.timeoutMs : 2500;
    const pollIntervalMs = Number.isFinite(options.pollIntervalMs) ? options.pollIntervalMs : 100;

    const current = verifyImageToolSelected(doc, { isVisible });
    if (current.ok) {
        const roots = visibleComposerRoots(doc, isVisible);
        if (roots.length !== 1) return { ok: false, reason: roots.length ? 'ambiguous_gemini_composer' : 'gemini_composer_missing' };
        const triggerResult = findTrigger(roots[0], isVisible);
        if (triggerResult.error) return { ok: false, reason: triggerResult.error };
        if (!isTriggerMenuOpen(triggerResult.trigger)) return { ok: true, status: 'already_selected' };
        const closed = await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return closed
            ? { ok: true, status: 'already_selected' }
            : { ok: false, reason: 'image_tool_menu_failed_to_close' };
    }
    if (current.reason === 'ambiguous_gemini_composer' || current.reason === 'ambiguous_selected_image_chip') {
        return current;
    }
    const roots = visibleComposerRoots(doc, isVisible);
    if (roots.length !== 1) {
        return { ok: false, reason: roots.length ? 'ambiguous_gemini_composer' : 'gemini_composer_missing' };
    }

    const triggerResult = findTrigger(roots[0], isVisible);
    if (triggerResult.error) return { ok: false, reason: triggerResult.error };
    triggerResult.trigger.click();

    const item = await waitFor(() => {
        const items = findImageToolItems(doc, isVisible);
        if (items.length > 1) return { error: 'ambiguous_image_tool_menu_item' };
        if (items.length === 1) return { item: items[0] };
        return null;
    }, { sleep, timeoutMs, pollIntervalMs });
    if (!item) {
        await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return { ok: false, reason: 'image_tool_menu_item_missing' };
    }
    if (item.error) {
        await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return { ok: false, reason: item.error };
    }
    if (isDisabled(item.item)) {
        await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return { ok: false, reason: 'image_tool_menu_item_disabled' };
    }

    const checked = item.item.getAttribute('aria-checked');
    if (checked === 'true') {
        // Never click a checked item: menuitemcheckbox activation would turn it off.
        const selected = await waitFor(() => {
            const result = verifyImageToolSelected(doc, { isVisible });
            return result.ok ? result : null;
        }, { sleep, timeoutMs, pollIntervalMs });
        if (!selected) {
            await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
            return { ok: false, reason: 'checked_image_tool_missing_composer_readback' };
        }
        const closed = await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return closed
            ? { ok: true, status: 'checked_item_readback' }
            : { ok: false, reason: 'image_tool_menu_failed_to_close' };
    }
    if (checked !== 'false') {
        await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return { ok: false, reason: 'image_tool_checked_state_unknown' };
    }

    item.item.click();
    const selected = await waitFor(() => {
        const result = verifyImageToolSelected(doc, { isVisible });
        return result.ok ? result : null;
    }, { sleep, timeoutMs, pollIntervalMs });
    if (!selected) {
        await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
        return { ok: false, reason: 'image_tool_selection_readback_failed' };
    }
    const closed = await closeUploadsMenu(triggerResult.trigger, { sleep, timeoutMs, pollIntervalMs });
    return closed
        ? { ok: true, status: 'selected_and_read_back' }
        : { ok: false, reason: 'image_tool_menu_failed_to_close' };
}

if (typeof module !== 'undefined' && module && module.exports) {
    module.exports = {
        ensureImageToolSelected,
        verifyImageToolSelected,
        isImageToolItem,
    };
}
