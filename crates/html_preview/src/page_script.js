// Runs in an isolated world of every page, so the page can neither see nor forge these reports.
// A headless browser draws no cursor, menu or drop-down list, so the editor is told to.
(() => {
    const report = message => __zedPreview(JSON.stringify(message));
    let cursor = "default";
    let select = null;

    const isOverText = (event) => {
        const range = document.caretRangeFromPoint(event.clientX, event.clientY);
        if (!range || range.startContainer.nodeType !== Node.TEXT_NODE) return false;
        const text = document.createRange();
        text.selectNodeContents(range.startContainer);
        return Array.from(text.getClientRects()).some(rect =>
            event.clientX >= rect.left && event.clientX <= rect.right &&
            event.clientY >= rect.top && event.clientY <= rect.bottom);
    };

    const cursorFor = (event) => {
        const target = event.composedPath()[0];
        if (!(target instanceof Element)) return "default";
        const style = getComputedStyle(target).cursor.split(",").pop().trim();
        if (style !== "auto") return style;
        if (target.closest("a[href]")) return "pointer";
        const typed = target.matches(
            "textarea, input:not([type]), input[type=text], input[type=search], input[type=email], " +
            "input[type=url], input[type=tel], input[type=password], input[type=number]");
        return typed || target.isContentEditable || isOverText(event) ? "text" : "default";
    };

    addEventListener("mousemove", event => {
        const next = cursorFor(event);
        if (next !== cursor) {
            cursor = next;
            report({ kind: "cursor", cursor });
        }
    }, true);

    addEventListener("contextmenu", event => {
        const target = event.composedPath()[0];
        const editable = target instanceof Element &&
            (target.isContentEditable || target.matches("input, textarea"));
        const selected = String(getSelection()) !== "";
        // The page's own handlers run after this one, and may claim the click.
        setTimeout(() => {
            if (!event.defaultPrevented) report({ kind: "menu", editable, selected });
        });
    }, true);

    addEventListener("mousedown", event => {
        const target = event.composedPath()[0];
        const element = target instanceof Element ? target.closest("select") : null;
        if (!element || event.button !== 0 || element.disabled || element.multiple || element.size > 1) return;
        event.preventDefault();
        element.focus();
        select = element;
        report({
            kind: "select",
            options: Array.from(element.options, option => ({
                label: option.label,
                group: option.parentElement instanceof HTMLOptGroupElement ? option.parentElement.label : null,
                disabled: option.disabled || Boolean(option.parentElement.disabled),
                selected: option.selected,
            })),
        });
    }, true);

    // An embedded page is given the height of its content.
    if (window === top) {
        addEventListener("DOMContentLoaded", () => {
            const body = document.body;
            if (!body) return;
            const measure = () => {
                const margin = parseFloat(getComputedStyle(body).marginBottom) || 0;
                const height = Math.ceil(body.getBoundingClientRect().bottom + scrollY + margin);
                report({ kind: "height", height });
            };
            new ResizeObserver(measure).observe(body);
        });
    }

    globalThis.zedChooseOption = index => {
        if (!select || select.selectedIndex === index) return;
        select.selectedIndex = index;
        select.dispatchEvent(new Event("input", { bubbles: true }));
        select.dispatchEvent(new Event("change", { bubbles: true }));
    };
})();
