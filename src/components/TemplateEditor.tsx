import { forwardRef, useEffect, useImperativeHandle, useRef } from "react";
import { filenameVariables } from "../lib/filenameTemplate";

export type TemplateEditorHandle = {
  /// 在光标处插入变量芯片；光标不在编辑器内时追加到末尾。
  insertToken: (token: string) => void;
};

type TemplateEditorProps = {
  value: string;
  onChange: (value: string) => void;
  onFocus?: () => void;
  placeholder?: string;
  ariaLabel: string;
};

// 已知变量 token → 芯片上显示的中文名；未知占位符按普通文本处理，避免误判用户手写内容。
const labelByToken = new Map<string, string>(filenameVariables.map(variable => [variable.token, variable.label]));

type TemplateSegment = { kind: "text"; text: string } | { kind: "token"; token: string };

// macOS 的 WKWebView 在没有文本节点的位置不渲染光标：编辑器首尾或相邻两个胶囊之间
// 若只有元素节点，点击和方向键都无法把光标放过去。补一个零宽空格作为光标锚点，
// 序列化时再剔除，模板字符串本身不受影响；Windows 端保持原逻辑不动。
const CARET_ANCHOR = "\u200B";
const needsCaretAnchors = /Macintosh/.test(navigator.userAgent);

function isChip(node: Node | null): node is HTMLElement {
  return !!node && node.nodeType === Node.ELEMENT_NODE && !!(node as HTMLElement).dataset.token;
}

// 空文本节点同样没有可落光标的字符，不能当作锚点。
function hasCaretText(node: Node | null): boolean {
  return !!node && node.nodeType === Node.TEXT_NODE && (node.textContent ?? "").length > 0;
}

// 纯零宽空格文本节点就是光标锚点。
function isAnchorText(node: Node | null): node is Text {
  return !!node && node.nodeType === Node.TEXT_NODE && (node.textContent ?? "").replace(/\u200B/g, "").length === 0 && (node.textContent ?? "").length > 0;
}

type CollapsedCaret = { node: Node; offset: number };

function getCollapsedCaret(root: HTMLElement): CollapsedCaret | null {
  const selection = window.getSelection();
  if (!selection || selection.rangeCount === 0 || !selection.isCollapsed) return null;
  const node = selection.anchorNode;
  const offset = selection.anchorOffset;
  if (!node || !root.contains(node)) return null;
  return { node, offset };
}

function placeCaret(node: Node, offset: number) {
  const range = document.createRange();
  range.setStart(node, offset);
  range.collapse(true);
  const selection = window.getSelection();
  if (!selection) return;
  selection.removeAllRanges();
  selection.addRange(range);
}

function childIndex(root: HTMLElement, node: Node): number {
  return Array.prototype.indexOf.call(root.childNodes, node);
}

// 把光标放到元素后面：优先落在后续文本（含锚点）里，没有后续文本时退回前一个文本末尾。
function caretAfterElement(root: HTMLElement, element: Node) {
  let next: Node | null = element.nextSibling;
  while (next && next.nodeType === Node.TEXT_NODE && (next.textContent ?? "").length === 0) next = next.nextSibling;
  if (next && next.nodeType === Node.TEXT_NODE) {
    placeCaret(next, 0);
    return;
  }
  if (next) {
    placeCaret(root, childIndex(root, next));
    return;
  }
  let prev: Node | null = element.previousSibling;
  while (prev && prev.nodeType === Node.TEXT_NODE && (prev.textContent ?? "").length === 0) prev = prev.previousSibling;
  if (prev && prev.nodeType === Node.TEXT_NODE) placeCaret(prev, (prev.textContent ?? "").length);
  else placeCaret(root, root.childNodes.length);
}

// 把光标放到元素前面：优先落在前一个文本（含锚点）末尾。
function caretBeforeElement(root: HTMLElement, element: Node) {
  let prev: Node | null = element.previousSibling;
  while (prev && prev.nodeType === Node.TEXT_NODE && (prev.textContent ?? "").length === 0) prev = prev.previousSibling;
  if (prev && prev.nodeType === Node.TEXT_NODE) placeCaret(prev, (prev.textContent ?? "").length);
  else placeCaret(root, childIndex(root, element));
}

// 跳过锚点和空文本，找到左边/右边真正的内容节点。
function previousContent(node: Node): Node | null {
  let current: Node | null = node.previousSibling;
  while (current) {
    if (current.nodeType === Node.TEXT_NODE) {
      if (isAnchorText(current) || (current.textContent ?? "").length === 0) {
        current = current.previousSibling;
        continue;
      }
      return current;
    }
    return current;
  }
  return null;
}

function nextContent(node: Node): Node | null {
  let current: Node | null = node.nextSibling;
  while (current) {
    if (current.nodeType === Node.TEXT_NODE) {
      if (isAnchorText(current) || (current.textContent ?? "").length === 0) {
        current = current.nextSibling;
        continue;
      }
      return current;
    }
    return current;
  }
  return null;
}

// 光标左侧连续零宽锚点的起点；返回 -1 表示左侧只剩锚点。
function skipAnchorsLeft(text: Text, offset: number): number {
  let index = offset - 1;
  while (index >= 0 && text.data[index] === CARET_ANCHOR) index -= 1;
  return index;
}

// 右方向键：锚点不占按键，胶囊按一个整体一次跨过，普通文字保持默认行为。
function moveCaretRight(root: HTMLElement, caret: CollapsedCaret): boolean {
  const { node, offset } = caret;
  if (node.nodeType !== Node.TEXT_NODE) return false;
  const text = node as Text;
  const data = text.data;

  if (offset < data.length) {
    if (data[offset] !== CARET_ANCHOR) return false;
    let index = offset;
    while (index < data.length && data[index] === CARET_ANCHOR) index += 1;
    if (index < data.length) {
      // 跳过锚点后再越过一个真实字符
      placeCaret(text, index + 1);
      return true;
    }
    const next = nextContent(text);
    if (isChip(next)) caretAfterElement(root, next);
    else if (next && next.nodeType === Node.TEXT_NODE) placeCaret(next, 0);
    return true;
  }

  // 文本末尾紧邻胶囊时，一次按键跨过整个胶囊
  const next = nextContent(text);
  if (isChip(next)) {
    caretAfterElement(root, next);
    return true;
  }
  return false;
}

// 左方向键：规则与右方向键对称。
function moveCaretLeft(root: HTMLElement, caret: CollapsedCaret): boolean {
  const { node, offset } = caret;
  if (node.nodeType !== Node.TEXT_NODE) return false;
  const text = node as Text;
  const data = text.data;

  if (offset > 0) {
    if (data[offset - 1] !== CARET_ANCHOR) return false;
    const index = skipAnchorsLeft(text, offset);
    if (index >= 0) {
      // 跳过锚点后再越过一个真实字符
      placeCaret(text, index);
      return true;
    }
    const prev = previousContent(text);
    if (isChip(prev)) caretBeforeElement(root, prev);
    else if (prev && prev.nodeType === Node.TEXT_NODE) placeCaret(prev, (prev.textContent ?? "").length);
    else if (prev) caretBeforeElement(root, prev);
    else placeCaret(text, 0);
    return true;
  }

  // 文本开头之前紧邻胶囊时，一次按键跨过整个胶囊
  const prev = previousContent(text);
  if (isChip(prev)) {
    caretBeforeElement(root, prev);
    return true;
  }
  return false;
}

// 删除左侧的真实内容；锚点本身不消耗删除次数。
function removePreviousContent(root: HTMLElement, node: Node): boolean {
  const target = previousContent(node);
  if (!target) return false;
  if (target.nodeType === Node.TEXT_NODE) {
    const text = target as Text;
    let index = text.data.length - 1;
    while (index >= 0 && text.data[index] === CARET_ANCHOR) index -= 1;
    if (index >= 0) {
      text.deleteData(index, 1);
      return true;
    }
    text.remove();
    return true;
  }
  const element = target as HTMLElement;
  if (!root.contains(element)) return false;
  element.remove();
  return true;
}

function removeNextContent(root: HTMLElement, node: Node): boolean {
  const target = nextContent(node);
  if (!target) return false;
  if (target.nodeType === Node.TEXT_NODE) {
    const text = target as Text;
    let index = 0;
    while (index < text.data.length && text.data[index] === CARET_ANCHOR) index += 1;
    if (index < text.data.length) {
      text.deleteData(index, 1);
      return true;
    }
    text.remove();
    return true;
  }
  const element = target as HTMLElement;
  if (!root.contains(element)) return false;
  element.remove();
  return true;
}

// Backspace：跳过锚点直接删真实内容，光标留在原处，避免空删一次。
function deleteBackward(root: HTMLElement, caret: CollapsedCaret): boolean {
  const { node, offset } = caret;
  if (node.nodeType !== Node.TEXT_NODE) return false;
  const text = node as Text;
  if (offset > 0) {
    if (text.data[offset - 1] !== CARET_ANCHOR) return false;
    const index = skipAnchorsLeft(text, offset);
    if (index >= 0) {
      text.deleteData(index, 1);
      return true;
    }
    // 左侧只剩锚点：删锚点前面的真实内容；开头处则什么都不做
    removePreviousContent(root, text);
    return true;
  }
  return removePreviousContent(root, text);
}

// Delete：与 Backspace 方向相反，规则一致。
function deleteForward(root: HTMLElement, caret: CollapsedCaret): boolean {
  const { node, offset } = caret;
  if (node.nodeType !== Node.TEXT_NODE) return false;
  const text = node as Text;
  if (offset < text.data.length) {
    if (text.data[offset] !== CARET_ANCHOR) return false;
    let index = offset;
    while (index < text.data.length && text.data[index] === CARET_ANCHOR) index += 1;
    if (index < text.data.length) {
      text.deleteData(index, 1);
      return true;
    }
    removeNextContent(root, text);
    return true;
  }
  return removeNextContent(root, text);
}

function createCaretAnchor() {
  return document.createTextNode(CARET_ANCHOR);
}

// 只在缺失的位置补锚点：开头是胶囊、结尾是胶囊、以及两个胶囊之间没有可落光标的文本。
function ensureCaretAnchors(root: HTMLElement) {
  if (!needsCaretAnchors) return;
  if (root.firstChild && !hasCaretText(root.firstChild)) {
    root.insertBefore(createCaretAnchor(), root.firstChild);
  }
  let previousChip: Node | null = null;
  Array.from(root.childNodes).forEach(node => {
    if (isChip(node)) {
      if (previousChip) root.insertBefore(createCaretAnchor(), node);
      previousChip = node;
    } else if (hasCaretText(node) || node.nodeType !== Node.TEXT_NODE) {
      // 正常文本或其它元素能提供光标位置；空文本节点则不能，继续视为紧邻胶囊。
      previousChip = null;
    }
  });
  if (root.lastChild && !hasCaretText(root.lastChild)) root.appendChild(createCaretAnchor());
}

function parseTemplate(value: string): TemplateSegment[] {
  const segments: TemplateSegment[] = [];
  const pattern = /%[A-Z_]+%/g;
  let cursor = 0;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(value)) !== null) {
    const token = match[0];
    if (!labelByToken.has(token)) continue;
    if (match.index > cursor) segments.push({ kind: "text", text: value.slice(cursor, match.index) });
    segments.push({ kind: "token", token });
    cursor = match.index + token.length;
  }
  if (cursor < value.length) segments.push({ kind: "text", text: value.slice(cursor) });
  return segments;
}

function createChip(token: string): HTMLSpanElement {
  const chip = document.createElement("span");
  // 复用全局 .icon-tooltip 悬停提示，鼠标移上去显示原始 %TOKEN%。
  chip.className = "template-chip icon-tooltip";
  chip.contentEditable = "false";
  chip.dataset.token = token;
  chip.dataset.tooltip = token;
  chip.textContent = labelByToken.get(token) ?? token;
  return chip;
}

// 把编辑区还原成模板字符串：芯片取回原始占位符，其余节点拼回文本。
function serializeTemplate(root: HTMLElement): string {
  let result = "";
  root.childNodes.forEach(node => {
    if (node.nodeType === Node.TEXT_NODE) {
      const text = node.textContent ?? "";
      result += needsCaretAnchors ? text.replace(/\u200B/g, "") : text;
    } else if (node.nodeType === Node.ELEMENT_NODE) {
      const element = node as HTMLElement;
      if (element.dataset.token) result += element.dataset.token;
      else if (element.tagName === "BR") result += " ";
      else result += serializeTemplate(element);
    }
  });
  return result;
}

function renderTemplate(root: HTMLElement, value: string) {
  root.textContent = "";
  for (const segment of parseTemplate(value)) {
    root.appendChild(segment.kind === "token" ? createChip(segment.token) : document.createTextNode(segment.text));
  }
  ensureCaretAnchors(root);
  // 内容为空时胶囊已全部删除，macOS 仍留一个零宽空格供光标落脚；
  // 占位提示由 value 驱动的 is-empty 类控制，避免这个锚点把文案顶掉。
  if (needsCaretAnchors && !root.firstChild) root.appendChild(createCaretAnchor());
}

/// 模板编辑器：把预设变量渲染成芯片，用户手打的文字保持普通文本，内部始终以 %TOKEN% 字符串对外。
const TemplateEditor = forwardRef<TemplateEditorHandle, TemplateEditorProps>(function TemplateEditor(
  { value, onChange, onFocus, placeholder, ariaLabel },
  ref,
) {
  const rootRef = useRef<HTMLDivElement>(null);
  // 最近一次写入 DOM 的模板；用于区分「自己输入引发的变化」与「外部重置」，避免重建 DOM 打断光标和输入法。
  const renderedValue = useRef<string | null>(null);
  // 输入法组合输入期间不动 DOM，避免打断候选；组合结束后再补回可能被删掉的光标锚点。
  const composingRef = useRef(false);

  const commit = () => {
    const root = rootRef.current;
    if (!root) return;
    const next = serializeTemplate(root);
    if (!composingRef.current) ensureCaretAnchors(root);
    renderedValue.current = next;
    onChange(next);
  };

  // 只在 macOS 锚点模式、光标为闭合状态且没有修饰键时接管按键；
  // 方向键跳过锚点、胶囊整体跨过，删除键跳过锚点删真实内容。Windows 完全走浏览器默认行为。
  const handleKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Enter") {
      event.preventDefault();
      return;
    }
    if (!needsCaretAnchors || composingRef.current || event.nativeEvent.isComposing) return;
    if (event.shiftKey || event.metaKey || event.ctrlKey || event.altKey) return;
    const root = rootRef.current;
    if (!root) return;
    const caret = getCollapsedCaret(root);
    if (!caret) return;

    if (event.key === "ArrowRight") {
      if (moveCaretRight(root, caret)) event.preventDefault();
    } else if (event.key === "ArrowLeft") {
      if (moveCaretLeft(root, caret)) event.preventDefault();
    } else if (event.key === "Backspace") {
      if (deleteBackward(root, caret)) {
        event.preventDefault();
        commit();
      }
    } else if (event.key === "Delete") {
      if (deleteForward(root, caret)) {
        event.preventDefault();
        commit();
      }
    }
  };

  useImperativeHandle(ref, () => ({
    insertToken: (token: string) => {
      const root = rootRef.current;
      if (!root) return;
      root.focus();
      const selection = window.getSelection();
      let range: Range | null = null;
      if (selection && selection.rangeCount > 0) {
        const candidate = selection.getRangeAt(0);
        if (root.contains(candidate.commonAncestorContainer)) range = candidate;
      }
      if (!range) {
        range = document.createRange();
        range.selectNodeContents(root);
        range.collapse(false);
      }
      range.deleteContents();
      const chip = createChip(token);
      range.insertNode(chip);
      ensureCaretAnchors(root);
      const after = document.createRange();
      after.setStartAfter(chip);
      after.collapse(true);
      selection?.removeAllRanges();
      selection?.addRange(after);
      commit();
    },
  }));

  useEffect(() => {
    const root = rootRef.current;
    if (!root || renderedValue.current === value) return;
    renderTemplate(root, value);
    renderedValue.current = value;
  }, [value]);

  return (
    <div
      ref={rootRef}
      className={`template-editor${needsCaretAnchors && value.length === 0 ? " is-empty" : ""}`}
      role="textbox"
      aria-label={ariaLabel}
      aria-multiline="false"
      contentEditable
      suppressContentEditableWarning
      data-placeholder={placeholder}
      onFocus={onFocus}
      onInput={commit}
      onCompositionStart={() => { composingRef.current = true; }}
      onCompositionEnd={() => {
        composingRef.current = false;
        if (rootRef.current) ensureCaretAnchors(rootRef.current);
      }}
      onKeyDown={handleKeyDown}
      onPaste={event => {
        event.preventDefault();
        const text = event.clipboardData.getData("text/plain").replace(/[\r\n]+/g, " ");
        const selection = window.getSelection();
        if (!selection || selection.rangeCount === 0) return;
        const range = selection.getRangeAt(0);
        range.deleteContents();
        const node = document.createTextNode(text);
        range.insertNode(node);
        range.setStartAfter(node);
        range.collapse(true);
        selection.removeAllRanges();
        selection.addRange(range);
        commit();
      }}
    />
  );
});

export default TemplateEditor;
