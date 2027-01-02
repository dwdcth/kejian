/* 刻简离线 Word / 思源风格所见即所得笔记编辑器（零外部依赖、纯 DOM 构建） */
(function () {
  "use strict";

  var MODE_KEY = "kejian.noteEditorMode";
  var MAX_UNDO = 100;
  var MAX_INDENT = 6;
  var SYNC_DEBOUNCE_MS = 160;
  var UNDO_DEBOUNCE_MS = 320;
  var CALLOUT_TYPES = ["NOTE", "TIP", "INFO", "IMPORTANT", "WARNING", "CAUTION"];
  var CALLOUT_LABELS = {
    NOTE: "说明",
    TIP: "技巧",
    INFO: "信息",
    IMPORTANT: "重要",
    WARNING: "警告",
    CAUTION: "注意"
  };

  var SLASH_COMMANDS = [
    { id: "p", icon: "¶", label: "正文", hint: "普通段落", keys: "p text paragraph zhengwen zw" },
    { id: "h1", icon: "H1", label: "标题 1", hint: "# ", keys: "h1 heading title biaoti bt bt1 1" },
    { id: "h2", icon: "H2", label: "标题 2", hint: "## ", keys: "h2 heading title biaoti bt bt2 2" },
    { id: "h3", icon: "H3", label: "标题 3", hint: "### ", keys: "h3 heading title biaoti bt bt3 3" },
    { id: "todo", icon: "☑", label: "待办任务", hint: "[] ", keys: "todo task checkbox daiban renwu db rw dbrw" },
    { id: "bullet", icon: "•", label: "无序列表", hint: "- ", keys: "ul bullet list wuxu liebiao wx lb wxlb" },
    { id: "ordered", icon: "1.", label: "有序列表", hint: "1. ", keys: "ol ordered number youxu liebiao yx lb yxlb" },
    { id: "quote", icon: "❝", label: "引用", hint: "> ", keys: "quote blockquote yinyong yy" },
    { id: "callout", icon: "◈", label: "提示块", hint: "> [!NOTE]", keys: "callout note tip tishi ts tsk" },
    { id: "code", icon: "</>", label: "代码块", hint: "```", keys: "code pre daima dm dmk" },
    { id: "mermaid", icon: "◇", label: "Mermaid 图表", hint: "流程图/时序/甘特", keys: "mermaid mmd flowchart sequence gantt mindmap tubiao tb lct" },
    { id: "dot", icon: "◈", label: "Graphviz 关系图", hint: "DOT 布局", keys: "dot graphviz digraph guanxitu gxt" },
    { id: "plantuml", icon: "▤", label: "PlantUML 图表", hint: "时序/活动/WBS", keys: "plantuml puml uml shixutu sxt" },
    { id: "svgbob", icon: "▦", label: "ASCII 矢量图", hint: "svgbob 框图", keys: "svgbob bob ascii kuangtu kt" },
    { id: "d2", icon: "◰", label: "D2 架构图", hint: "声明式架构", keys: "d2 architecture jiagoutu jgt" },
    { id: "dbml", icon: "⛁", label: "DBML 数据模型", hint: "数据库 ER", keys: "dbml er schema shujumoxing sjmx" },
    { id: "wavedrom", icon: "∿", label: "WaveDrom 波形图", hint: "时序波形", keys: "wavedrom wave timing boxing boxingtu bxt" },
    { id: "echarts", icon: "📊", label: "ECharts 统计图", hint: "柱/折/饼/雷达", keys: "echarts echart bar line pie tongjitu tjt" },
    { id: "vega-lite", icon: "📈", label: "Vega-Lite 图表", hint: "分组/散点/面积", keys: "vega vegalite vl chart tubiao tb" },
    { id: "chart", icon: "◔", label: "通用统计图", hint: "32种 JSON 图表", keys: "chart charts gauge heatmap tongjitu tjt" },
    { id: "abc", icon: "𝄞", label: "五线谱 (ABC)", hint: "乐谱渲染", keys: "abc music score staff wuxianpu yuepu wxp yp" },
    { id: "table", icon: "⊞", label: "表格 3×3", hint: "表头 + 2 行", keys: "table grid biaoge bg" },
    { id: "divider", icon: "—", label: "分割线", hint: "---", keys: "hr divider line fengexian fgx" },
    { id: "time_entry", icon: "⏱", label: "@time 工时记录", hint: "记录工时", keys: "time @time log work gongshi gs jishi js" },
    { id: "image", icon: "🖼", label: "插入图片", hint: "上传本地图片", keys: "image img photo tupian tp" }
  ];

  var CONVERT_TYPES = [
    { id: "p", label: "正文" },
    { id: "h1", label: "H1" },
    { id: "h2", label: "H2" },
    { id: "h3", label: "H3" },
    { id: "h4", label: "H4" },
    { id: "todo", label: "待办" },
    { id: "bullet", label: "无序" },
    { id: "ordered", label: "有序" },
    { id: "quote", label: "引用" },
    { id: "callout", label: "提示" },
    { id: "code", label: "代码" }
  ];

  var docListenersBound = false;
  var activeState = null;

  /* ---------------- 通用工具 ---------------- */

  function toast(msg) {
    var bar = document.getElementById("toast-bar");
    if (!bar) {
      bar = document.createElement("div");
      bar.id = "toast-bar";
      bar.className = "toast-bar";
      document.body.appendChild(bar);
    }
    var item = document.createElement("div");
    item.className = "toast";
    item.textContent = String(msg);
    bar.appendChild(item);
    window.setTimeout(function () {
      if (item.parentNode) item.parentNode.removeChild(item);
    }, 2800);
  }

  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clearNode(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function pad2(n) {
    return n < 10 ? "0" + n : String(n);
  }

  function defaultTimeSpanToken() {
    var now = new Date();
    var mins = Math.floor(now.getMinutes() / 15) * 15;
    var startTotal = now.getHours() * 60 + mins;
    var endTotal = (startTotal + 30) % (24 * 60);
    return (
      pad2(Math.floor(startTotal / 60)) +
      ":" +
      pad2(startTotal % 60) +
      "-" +
      pad2(Math.floor(endTotal / 60)) +
      ":" +
      pad2(endTotal % 60)
    );
  }

  function safeImageSrc(src) {
    if (typeof src !== "string") return false;
    var trimmed = src.trim();
    if (trimmed.length <= "/storage/".length) return false;
    if (trimmed.indexOf("/storage/") !== 0) return false;
    if (trimmed.indexOf("/storage//") === 0) return false;
    if (trimmed.indexOf("\\") !== -1) return false;
    if (/[\x00-\x1f\x7f\s]/.test(trimmed)) return false;
    return true;
  }

  function copyPlainText(text) {
    var val = String(text || "");
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(val).then(
        function () {
          toast("已复制代码");
        },
        function () {
          fallbackCopy(val);
        }
      );
      return;
    }
    fallbackCopy(val);
  }

  function fallbackCopy(val) {
    var ta = document.createElement("textarea");
    ta.value = val;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.left = "-9999px";
    ta.style.top = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      toast("已复制代码");
    } catch (_err) {
      toast("复制失败，请手动复制");
    }
    document.body.removeChild(ta);
  }

  function loadMode() {
    try {
      var saved = window.localStorage.getItem(MODE_KEY);
      if (saved === "source" || saved === "wysiwyg") return saved;
    } catch (_err) {
      /* ignore */
    }
    return "wysiwyg";
  }

  function saveMode(mode) {
    try {
      window.localStorage.setItem(MODE_KEY, mode);
    } catch (_err) {
      /* ignore */
    }
  }

  function parseD13Refs(root) {
    var script = document.getElementById("kejian-d13-refs");
    if (!script && root) script = root.querySelector("#kejian-d13-refs");
    if (!script) return {};
    var raw = (script.textContent || "").trim();
    if (!raw) return {};
    try {
      var parsed = JSON.parse(raw);
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch (_err) {
      return {};
    }
  }

  function lookupD13Ref(state, anchor) {
    if (!anchor) return null;
    var refs = state.d13Refs || {};
    if (refs[anchor]) return refs[anchor];
    var bare = anchor.charAt(0) === "^" ? anchor.slice(1) : "^" + anchor;
    return refs[bare] || null;
  }

  function isHex8(s) {
    if (s.length !== 8) return false;
    for (var i = 0; i < 8; i++) {
      var c = s.charCodeAt(i);
      var ok = (c >= 48 && c <= 57) || (c >= 97 && c <= 102);
      if (!ok) return false;
    }
    return true;
  }

  function stripD13Anchor(line) {
    var trimmed = line.replace(/\s+$/, "");
    var n = trimmed.length;
    if (n >= 11) {
      var start = n - 11;
      if (
        trimmed.charAt(start) === "^" &&
        (trimmed.charAt(start + 1) === "t" || trimmed.charAt(start + 1) === "e") &&
        trimmed.charAt(start + 2) === "_" &&
        isHex8(trimmed.slice(start + 3))
      ) {
        if (start === 0 || /\s/.test(trimmed.charAt(start - 1))) {
          return {
            text: trimmed.slice(0, start).replace(/\s+$/, ""),
            anchor: trimmed.slice(start)
          };
        }
      }
    }
    return { text: line, anchor: "" };
  }

  function formatAnchorSuffix(anchor) {
    if (!anchor) return "";
    return " " + (anchor.charAt(0) === "^" ? anchor : "^" + anchor);
  }

  function buildTaskStatusUrl(template, taskId) {
    var enc = encodeURIComponent(taskId);
    if (template) {
      if (template.indexOf("{task_id}") !== -1) {
        return template.replace("{task_id}", enc);
      }
      if (template.indexOf("{id}") !== -1) {
        return template.replace("{id}", enc);
      }
      if (template.indexOf("__ID__") !== -1) {
        return template.replace("__ID__", enc);
      }
      if (template.indexOf("__TASK_ID__") !== -1) {
        return template.replace("__TASK_ID__", enc);
      }
      if (template.indexOf(":task_id") !== -1) {
        return template.replace(":task_id", enc);
      }
      if (template.indexOf(":id") !== -1) {
        return template.replace(":id", enc);
      }
    }
    return "/web/tasks/" + enc + "/status";
  }

  function getIndentLevel(ws) {
    var spaces = 0;
    for (var i = 0; i < ws.length; i++) {
      spaces += ws.charAt(i) === "\t" ? 2 : 1;
    }
    return Math.max(0, Math.min(MAX_INDENT, Math.floor(spaces / 2)));
  }

  function repeatStr(s, count) {
    var out = "";
    for (var i = 0; i < count; i++) out += s;
    return out;
  }

  /* ---------------- 内联 Markdown 解析 / 序列化（零 HTML 注入） ---------------- */

  function findClosing(str, delim, fromIdx) {
    var idx = str.indexOf(delim, fromIdx);
    while (idx !== -1) {
      if (idx > fromIdx && str.charAt(idx - 1) !== "\\") {
        if (delim === "*" && (str.charAt(idx + 1) === "*" || str.charAt(idx - 1) === "*")) {
          idx = str.indexOf(delim, idx + 1);
          continue;
        }
        return idx;
      }
      idx = str.indexOf(delim, idx + 1);
    }
    return -1;
  }

  function appendInlineNodes(container, text) {
    if (!text) return;
    var i = 0;
    var len = text.length;
    var buf = "";

    function flushBuf() {
      if (buf) {
        container.appendChild(document.createTextNode(buf));
        buf = "";
      }
    }

    while (i < len) {
      /* 行内代码 `code` */
      if (text.charAt(i) === "`") {
        var codeEnd = text.indexOf("`", i + 1);
        if (codeEnd > i + 1) {
          flushBuf();
          var codeEl = el("code", "wysiwyg-inline-code", text.slice(i + 1, codeEnd));
          container.appendChild(codeEl);
          i = codeEnd + 1;
          continue;
        }
      }

      /* 双向链接 [[target]] */
      if (text.charAt(i) === "[" && text.charAt(i + 1) === "[") {
        var wikiEnd = text.indexOf("]]", i + 2);
        if (wikiEnd > i + 2) {
          var target = text.slice(i + 2, wikiEnd);
          if (target.indexOf("\n") === -1) {
            flushBuf();
            var a = el("a", "wiki-link", target);
            a.setAttribute("data-wiki-target", target);
            a.setAttribute("href", "/web/notes?q=" + encodeURIComponent(target));
            container.appendChild(a);
            i = wikiEnd + 2;
            continue;
          }
        }
      }

      /* 下划线 <u>...</u>（严格白名单，绝不解析任何其它标签） */
      if (text.slice(i, i + 3).toLowerCase() === "<u>") {
        var uClose = text.toLowerCase().indexOf("</u>", i + 3);
        if (uClose > i + 3) {
          flushBuf();
          var uEl = el("u");
          appendInlineNodes(uEl, text.slice(i + 3, uClose));
          container.appendChild(uEl);
          i = uClose + 4;
          continue;
        }
      }

      /* 粗体 **text** */
      if (text.charAt(i) === "*" && text.charAt(i + 1) === "*") {
        var boldEnd = findClosing(text, "**", i + 2);
        if (boldEnd > i + 2) {
          flushBuf();
          var strong = el("strong");
          appendInlineNodes(strong, text.slice(i + 2, boldEnd));
          container.appendChild(strong);
          i = boldEnd + 2;
          continue;
        }
      }

      /* 删除线 ~~text~~ */
      if (text.charAt(i) === "~" && text.charAt(i + 1) === "~") {
        var delEnd = findClosing(text, "~~", i + 2);
        if (delEnd > i + 2) {
          flushBuf();
          var del = el("del");
          appendInlineNodes(del, text.slice(i + 2, delEnd));
          container.appendChild(del);
          i = delEnd + 2;
          continue;
        }
      }

      /* 斜体 *text* */
      if (text.charAt(i) === "*" && text.charAt(i + 1) !== "*") {
        var emEnd = findClosing(text, "*", i + 1);
        if (emEnd > i + 1 && !/^\s/.test(text.slice(i + 1, emEnd))) {
          flushBuf();
          var em = el("em");
          appendInlineNodes(em, text.slice(i + 1, emEnd));
          container.appendChild(em);
          i = emEnd + 1;
          continue;
        }
      }

      buf += text.charAt(i);
      i += 1;
    }

    flushBuf();
  }

  function serializeInlineNode(node) {
    if (!node) return "";
    if (node.nodeType === 3) {
      return (node.nodeValue || "").replace(/\u00a0/g, " ").replace(/\u200b/g, "");
    }
    if (node.nodeType !== 1) return "";
    var tag = node.tagName.toUpperCase();
    if (tag === "BR") return "\n";
    if (tag === "CODE") {
      var codeTxt = (node.textContent || "").replace(/\u00a0/g, " ").replace(/\u200b/g, "");
      return codeTxt ? "`" + codeTxt + "`" : "";
    }
    if (tag === "A" && node.classList && node.classList.contains("wiki-link")) {
      var target = (node.textContent || node.getAttribute("data-wiki-target") || "")
        .replace(/\u200b/g, "")
        .trim();
      return target ? "[[" + target + "]]" : "";
    }

    var inner = serializeInlineChildren(node);
    if (!inner) return "";
    if (tag === "STRONG" || tag === "B") return "**" + inner + "**";
    if (tag === "EM" || tag === "I") return "*" + inner + "*";
    if (tag === "DEL" || tag === "S" || tag === "STRIKE") return "~~" + inner + "~~";
    if (tag === "U") return "<u>" + inner + "</u>";
    return inner;
  }

  function serializeInlineChildren(parent) {
    var out = "";
    var kids = parent.childNodes;
    for (var i = 0; i < kids.length; i++) {
      out += serializeInlineNode(kids[i]);
    }
    return out;
  }

  /* ---------------- 块级 Markdown 解析 ---------------- */

  function splitTableRow(line) {
    var s = line.trim();
    if (s.charAt(0) === "|") s = s.slice(1);
    if (s.length > 0 && s.charAt(s.length - 1) === "|" && s.charAt(s.length - 2) !== "\\") {
      s = s.slice(0, -1);
    }
    var cells = [];
    var cur = "";
    for (var i = 0; i < s.length; i++) {
      if (s.charAt(i) === "\\" && s.charAt(i + 1) === "|") {
        cur += "|";
        i += 1;
      } else if (s.charAt(i) === "|") {
        cells.push(cur.trim());
        cur = "";
      } else {
        cur += s.charAt(i);
      }
    }
    cells.push(cur.trim());
    return cells;
  }

  function isTableSeparator(line) {
    var trimmed = line.trim();
    if (!trimmed || trimmed.indexOf("|") === -1) return false;
    var cells = splitTableRow(trimmed);
    if (cells.length === 0) return false;
    for (var i = 0; i < cells.length; i++) {
      if (!/^:?-{2,}:?$/.test(cells[i])) return false;
    }
    return true;
  }

  function escapeTableCell(text) {
    return String(text || "").replace(/\r?\n/g, " ").replace(/\|/g, "\\|").trim();
  }

  function parseMarkdownToBlocks(md) {
    var normalized = String(md || "").replace(/\r\n/g, "\n").replace(/\r/g, "\n");
    if (!normalized) return [{ type: "p", text: "", indent: 0, anchor: "" }];

    var lines = normalized.split("\n");
    var blocks = [];
    var i = 0;

    while (i < lines.length) {
      var line = lines[i];

      /* 跳过空行 */
      if (/^\s*$/.test(line)) {
        i += 1;
        continue;
      }

      /* 围栏代码块 ```lang */
      var fenceMatch = line.match(/^(\s*)(`{3,}|~{3,})(.*)$/);
      if (fenceMatch) {
        var fenceChar = fenceMatch[2].charAt(0);
        var fenceLen = fenceMatch[2].length;
        var lang = (fenceMatch[3] || "").trim();
        var codeLines = [];
        i += 1;
        while (i < lines.length) {
          var closeRe = new RegExp("^\\s*" + fenceChar + "{" + fenceLen + ",}\\s*$");
          if (closeRe.test(lines[i])) {
            i += 1;
            break;
          }
          codeLines.push(lines[i]);
          i += 1;
        }
        blocks.push({ type: "code", lang: lang, text: codeLines.join("\n"), indent: 0, anchor: "" });
        continue;
      }

      /* 分割线 */
      if (/^\s*(?:---+|___+|\*\*\*+)\s*$/.test(line)) {
        blocks.push({ type: "divider", indent: 0, anchor: "" });
        i += 1;
        continue;
      }

      /* 表格 */
      if (
        line.indexOf("|") !== -1 &&
        i + 1 < lines.length &&
        isTableSeparator(lines[i + 1])
      ) {
        var headers = splitTableRow(line);
        var rows = [];
        i += 2;
        while (i < lines.length && lines[i].indexOf("|") !== -1 && !/^\s*$/.test(lines[i])) {
          var r = splitTableRow(lines[i]);
          while (r.length < headers.length) r.push("");
          if (r.length > headers.length) r.length = headers.length;
          rows.push(r);
          i += 1;
        }
        if (rows.length === 0) {
          rows.push(headers.map(function () { return ""; }));
        }
        blocks.push({ type: "table", headers: headers, rows: rows, indent: 0, anchor: "" });
        continue;
      }

      /* 引用 / 提示块 */
      if (/^\s*>\s?/.test(line)) {
        var qLines = [];
        while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
          qLines.push(lines[i].replace(/^\s*>\s?/, ""));
          i += 1;
        }
        var calloutMatch = qLines[0].match(/^\[!([A-Za-z]+)\]\s*(.*)$/);
        if (calloutMatch) {
          var cType = calloutMatch[1].toUpperCase();
          if (CALLOUT_TYPES.indexOf(cType) === -1) cType = "NOTE";
          var rest = qLines.slice(1);
          if (calloutMatch[2]) rest.unshift(calloutMatch[2]);
          blocks.push({
            type: "callout",
            calloutType: cType,
            text: rest.join("\n"),
            indent: 0,
            anchor: ""
          });
        } else {
          blocks.push({
            type: "quote",
            text: qLines.join("\n"),
            indent: 0,
            anchor: ""
          });
        }
        continue;
      }

      /* 单独图片块 ![alt](src) 或带 width 的 <img src="..." alt="..." width="320"> */
      var imgMatch = line.match(/^!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)\s*$/);
      if (imgMatch) {
        blocks.push({
          type: "image",
          alt: imgMatch[1] || "",
          src: imgMatch[2] || "",
          width: null,
          indent: 0,
          anchor: ""
        });
        i += 1;
        continue;
      }
      var imgTagMatch = line.match(/^<img\s+([^>]+?)\/?\s*>\s*$/i);
      if (imgTagMatch) {
        var attrs = imgTagMatch[1];
        var srcM = attrs.match(/\bsrc\s*=\s*"([^"]*)"/i) || attrs.match(/\bsrc\s*=\s*'([^']*)'/i);
        if (srcM) {
          var altM = attrs.match(/\balt\s*=\s*"([^"]*)"/i) || attrs.match(/\balt\s*=\s*'([^']*)'/i);
          var wM = attrs.match(/\bwidth\s*=\s*"(\d{2,4})"/i) || attrs.match(/\bwidth\s*=\s*'(\d{2,4})'/i);
          var parsedW = wM ? Math.max(80, Math.min(1600, parseInt(wM[1], 10))) : null;
          blocks.push({
            type: "image",
            alt: altM ? altM[1].replace(/&quot;/g, '"').replace(/&lt;/g, "<").replace(/&amp;/g, "&") : "",
            src: srcM[1].replace(/&quot;/g, '"').replace(/&lt;/g, "<").replace(/&amp;/g, "&"),
            width: parsedW,
            indent: 0,
            anchor: ""
          });
          i += 1;
          continue;
        }
      }

      var stripped = stripD13Anchor(line);
      var cleanLine = stripped.text;
      var anchor = stripped.anchor;

      /* 标题 h1..h4 */
      var headingMatch = cleanLine.match(/^(#{1,4})\s+(.*)$/);
      if (headingMatch) {
        blocks.push({
          type: "h" + headingMatch[1].length,
          text: headingMatch[2],
          indent: 0,
          anchor: anchor
        });
        i += 1;
        continue;
      }

      /* 工时记录 - @time <span_token> <desc> */
      var timeMatch = cleanLine.match(/^(\s*)[-*+]\s+@time\s+(\S+)(?:\s+(.*))?$/);
      if (timeMatch) {
        blocks.push({
          type: "time_entry",
          indent: getIndentLevel(timeMatch[1]),
          spanToken: timeMatch[2],
          text: timeMatch[3] || "",
          anchor: anchor
        });
        i += 1;
        continue;
      }

      /* 待办 - [ ] / - [x] */
      var todoMatch = cleanLine.match(/^(\s*)[-*+]\s+\[([ xX])\]\s*(.*)$/);
      if (todoMatch) {
        blocks.push({
          type: "todo",
          indent: getIndentLevel(todoMatch[1]),
          checked: todoMatch[2].toLowerCase() === "x",
          text: todoMatch[3] || "",
          anchor: anchor
        });
        i += 1;
        continue;
      }

      /* 无序列表 */
      var bulletMatch = cleanLine.match(/^(\s*)[-*+]\s+(.*)$/);
      if (bulletMatch) {
        blocks.push({
          type: "bullet",
          indent: getIndentLevel(bulletMatch[1]),
          text: bulletMatch[2] || "",
          anchor: anchor
        });
        i += 1;
        continue;
      }

      /* 有序列表 */
      var ordMatch = cleanLine.match(/^(\s*)\d+\.\s+(.*)$/);
      if (ordMatch) {
        blocks.push({
          type: "ordered",
          indent: getIndentLevel(ordMatch[1]),
          text: ordMatch[2] || "",
          anchor: anchor
        });
        i += 1;
        continue;
      }

      /* 普通段落 */
      blocks.push({
        type: "p",
        text: cleanLine,
        indent: 0,
        anchor: anchor
      });
      i += 1;
    }

    if (blocks.length === 0) {
      blocks.push({ type: "p", text: "", indent: 0, anchor: "" });
    }
    return blocks;
  }

  /* ---------------- 块 DOM 构建 ---------------- */

  function createHandle() {
    var handle = el("button", "wysiwyg-handle", "⋮⋮");
    handle.setAttribute("type", "button");
    handle.setAttribute("contenteditable", "false");
    handle.setAttribute("draggable", "true");
    handle.setAttribute("title", "拖动排序 / 点击打开块菜单");
    handle.setAttribute("aria-label", "块操作菜单");
    return handle;
  }

  function applyIndent(blockEl, level) {
    var clamped = Math.max(0, Math.min(MAX_INDENT, parseInt(level, 10) || 0));
    blockEl.dataset.indent = String(clamped);
    blockEl.style.setProperty("--wysiwyg-indent", String(clamped));
  }

  function makeEditableContent(type, text, multiline) {
    var tag = type === "code" ? "code" : "div";
    var content = el(tag, "wysiwyg-block-content");
    content.setAttribute("contenteditable", "true");
    if (type === "code") {
      content.setAttribute("spellcheck", "false");
      content.textContent = text || "";
      return content;
    }
    if (multiline) {
      var lines = String(text || "").split("\n");
      for (var i = 0; i < lines.length; i++) {
        if (i > 0) content.appendChild(document.createElement("br"));
        appendInlineNodes(content, lines[i]);
      }
    } else {
      appendInlineNodes(content, text || "");
    }
    return content;
  }

  function createD13Pill(label, cls) {
    var pill = el("span", "wysiwyg-d13-pill " + (cls || ""), label);
    pill.setAttribute("contenteditable", "false");
    return pill;
  }

  function createBlockElement(state, data) {
    var type = data.type || "p";
    var block = el("div", "wysiwyg-block wysiwyg-" + type);
    block.dataset.blockType = type;
    applyIndent(block, data.indent || 0);
    if (data.anchor) {
      block.dataset.d13Anchor = data.anchor;
    }

    block.appendChild(createHandle());

    var body = el("div", "wysiwyg-block-body");

    if (type === "todo") {
      var ref = lookupD13Ref(state, data.anchor);
      var isDone = Boolean(data.checked);
      if (ref && typeof ref.done === "boolean") isDone = ref.done;
      block.dataset.checked = isDone ? "true" : "false";
      if (isDone) block.classList.add("is-checked");

      var cb = el("input", "wysiwyg-todo-check");
      cb.setAttribute("type", "checkbox");
      cb.setAttribute("data-d13-toggle", "1");
      cb.setAttribute("aria-label", "切换待办状态");
      cb.checked = isDone;
      body.appendChild(cb);

      var todoContent = makeEditableContent("todo", data.text || "", false);
      todoContent.setAttribute("data-placeholder", "待办事项…");
      body.appendChild(todoContent);

      var timerBtn = el("button", "wysiwyg-timer-btn", "▶");
      timerBtn.setAttribute("type", "button");
      timerBtn.setAttribute("contenteditable", "false");
      timerBtn.setAttribute("data-action", "d13-timer");
      timerBtn.setAttribute("title", "开始计时");
      body.appendChild(timerBtn);

      if (data.anchor) {
        body.appendChild(createD13Pill("已联动", "wysiwyg-d13-linked"));
      }
    } else if (type === "time_entry") {
      var token = data.spanToken || defaultTimeSpanToken();
      var pillWrap = el("span", "wysiwyg-time-pill");
      pillWrap.setAttribute("contenteditable", "false");
      pillWrap.appendChild(el("span", "wysiwyg-time-icon", "⏱ "));
      var tokenSpan = el("span", "wysiwyg-time-token", token);
      tokenSpan.setAttribute("contenteditable", "true");
      tokenSpan.setAttribute("spellcheck", "false");
      tokenSpan.setAttribute("title", "点击编辑时间段或时长");
      pillWrap.appendChild(tokenSpan);
      body.appendChild(pillWrap);

      var teContent = makeEditableContent("time_entry", data.text || "", false);
      teContent.setAttribute("data-placeholder", "工时描述…");
      body.appendChild(teContent);

      if (data.anchor) {
        body.appendChild(createD13Pill("已入库", "wysiwyg-d13-synced"));
      }
    } else if (type === "bullet") {
      var bMark = el("span", "wysiwyg-list-marker", "•");
      bMark.setAttribute("contenteditable", "false");
      body.appendChild(bMark);
      var bContent = makeEditableContent("bullet", data.text || "", false);
      bContent.setAttribute("data-placeholder", "列表项…");
      body.appendChild(bContent);
    } else if (type === "ordered") {
      var oMark = el("span", "wysiwyg-list-marker wysiwyg-ord-marker", "1.");
      oMark.setAttribute("contenteditable", "false");
      body.appendChild(oMark);
      var oContent = makeEditableContent("ordered", data.text || "", false);
      oContent.setAttribute("data-placeholder", "列表项…");
      body.appendChild(oContent);
    } else if (type === "callout") {
      var cType = (data.calloutType || "NOTE").toUpperCase();
      if (CALLOUT_TYPES.indexOf(cType) === -1) cType = "NOTE";
      block.dataset.calloutType = cType;
      var badge = el("button", "wysiwyg-callout-badge", CALLOUT_LABELS[cType] || cType);
      badge.setAttribute("type", "button");
      badge.setAttribute("contenteditable", "false");
      badge.setAttribute("data-action", "cycle-callout");
      badge.setAttribute("title", "点击切换提示类型");
      body.appendChild(badge);
      var cContent = makeEditableContent("callout", data.text || "", true);
      cContent.setAttribute("data-placeholder", "输入提示内容…");
      body.appendChild(cContent);
    } else if (type === "quote") {
      var qContent = makeEditableContent("quote", data.text || "", true);
      qContent.setAttribute("data-placeholder", "引用内容…");
      body.appendChild(qContent);
    } else if (type === "code") {
      var hdr = el("div", "wysiwyg-code-header");
      hdr.setAttribute("contenteditable", "false");
      var langInput = el("input", "wysiwyg-code-lang");
      langInput.setAttribute("type", "text");
      langInput.setAttribute("list", "kejian-code-lang-list");
      langInput.setAttribute("placeholder", "语言（留空自动识别，如 rust / mermaid）");
      langInput.value = data.lang || "";
      hdr.appendChild(langInput);
      var copyBtn = el("button", "wysiwyg-code-copy btn btn-sm", "复制");
      copyBtn.setAttribute("type", "button");
      copyBtn.setAttribute("data-action", "copy-code");
      hdr.appendChild(copyBtn);
      body.appendChild(hdr);
      var pre = el("pre", "wysiwyg-code-pre");
      var codeEd = makeEditableContent("code", data.text || "", true);
      pre.appendChild(codeEd);
      body.appendChild(pre);
      var previewWrap = el("div", "wysiwyg-diagram-preview hidden");
      previewWrap.setAttribute("contenteditable", "false");
      body.appendChild(previewWrap);
      var renderTimer = null;
      var renderSeq = 0;
      var renderCtrl = null;
      var isAbcLang = function (lg) {
        var k = String(lg || "").trim().toLowerCase();
        return ["abc", "abcjs", "music", "score", "staff"].indexOf(k) !== -1;
      };
      var isDiagramLang = function (lg) {
        var k = String(lg || "").trim().toLowerCase();
        return ["mermaid", "mmd", "dot", "graphviz", "plantuml", "puml", "uml", "svgbob", "bob", "ascii", "ascii-art", "d2", "dbml", "wavedrom", "wave", "c4", "structurizr", "chart", "charts", "charts-rs", "echarts", "echart", "vega-lite", "vegalite", "vl", "abc", "abcjs", "music", "score", "staff"].indexOf(k) !== -1;
      };
      var refreshPreview = function () {
        var lg = (langInput.value || "").trim();
        var renderUrl = state.root && state.root.getAttribute("data-render-rich-url");
        if (renderCtrl && typeof renderCtrl.abort === "function") {
          renderCtrl.abort();
          renderCtrl = null;
        }
        renderSeq += 1;
        var mySeq = renderSeq;
        if (!renderUrl || !isDiagramLang(lg)) {
          previewWrap.removeAttribute("data-diagram");
          previewWrap.classList.add("hidden");
          clearNode(previewWrap);
          return;
        }
        var src = (codeEd.textContent || "").replace(/\u00a0/g, " ").trim();
        if (!src) {
          previewWrap.removeAttribute("data-diagram");
          previewWrap.classList.add("hidden");
          clearNode(previewWrap);
          return;
        }
        var isDark = document.documentElement.getAttribute("data-theme") === "dark";
        var fetchOpts = {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          credentials: "same-origin",
          body: JSON.stringify({ kind: "diagram", lang: lg, source: src, dark: isDark })
        };
        if (typeof AbortController === "function") {
          renderCtrl = new AbortController();
          fetchOpts.signal = renderCtrl.signal;
        }
        fetch(renderUrl, fetchOpts)
          .then(function (r) { return r.json(); })
          .then(function (res) {
            if (mySeq !== renderSeq) return;
            clearNode(previewWrap);
            previewWrap.classList.remove("hidden");
            if (res && res.ok && typeof res.data_uri === "string" && res.data_uri.indexOf("data:image/svg+xml;base64,") === 0) {
              if (res.prefer_light_paper || isAbcLang(lg)) {
                previewWrap.setAttribute("data-diagram", "abc");
              } else {
                previewWrap.setAttribute("data-diagram", lg.toLowerCase());
              }
              var dimg = el("img", "kejian-diagram-img");
              dimg.setAttribute("src", res.data_uri);
              dimg.setAttribute("alt", lg + " 图表预览");
              previewWrap.appendChild(dimg);
            } else {
              previewWrap.removeAttribute("data-diagram");
              previewWrap.appendChild(el("p", "kejian-diagram-err", (res && res.error) ? res.error : "渲染失败"));
            }
          })
          .catch(function (err) {
            if (err && err.name === "AbortError") return;
            if (mySeq !== renderSeq) return;
            clearNode(previewWrap);
            previewWrap.removeAttribute("data-diagram");
            previewWrap.classList.remove("hidden");
            previewWrap.appendChild(el("p", "kejian-diagram-err", "离线或渲染请求失败，已保留源码"));
          });
      };
      var schedulePreview = function () {
        if (renderTimer) window.clearTimeout(renderTimer);
        renderTimer = window.setTimeout(refreshPreview, 260);
      };
      langInput.addEventListener("input", schedulePreview);
      codeEd.addEventListener("input", schedulePreview);
      if (isDiagramLang(data.lang || "")) {
        window.setTimeout(refreshPreview, 40);
      }
    } else if (type === "divider") {
      var hr = el("hr", "wysiwyg-divider-line");
      hr.setAttribute("contenteditable", "false");
      body.appendChild(hr);
    } else if (type === "table") {
      body.appendChild(buildTableTools());
      body.appendChild(buildTableElement(data.headers, data.rows));
    } else if (type === "image") {
      var src = data.src || "";
      var alt = data.alt || "";
      var initW = (typeof data.width === "number" && data.width >= 80) ? Math.min(1600, Math.round(data.width)) : null;
      block.dataset.imageAlt = alt;
      if (initW !== null) {
        block.dataset.imageWidth = String(initW);
      }
      var fig = el("figure", "wysiwyg-image-wrap");
      fig.setAttribute("contenteditable", "false");
      if (safeImageSrc(src)) {
        block.dataset.imageSrc = src;
        var stage = el("div", "wysiwyg-image-stage");
        var img = el("img", "wysiwyg-image-el");
        img.setAttribute("src", src);
        img.setAttribute("alt", alt);
        img.setAttribute("loading", "lazy");
        if (initW !== null) {
          img.style.width = initW + "px";
        }
        var handle = el("div", "wysiwyg-image-resize-handle");
        handle.setAttribute("title", "拖拽调整图片宽度");
        handle.addEventListener("pointerdown", function (ev) {
          ev.preventDefault();
          ev.stopPropagation();
          var startX = ev.clientX;
          var startW = img.getBoundingClientRect().width || initW || 320;
          var maxW = Math.max(120, (block.clientWidth || 720) - 24);
          handle.classList.add("dragging");
          function onMove(mv) {
            var nextW = Math.round(Math.max(80, Math.min(maxW, startW + (mv.clientX - startX))));
            img.style.width = nextW + "px";
            block.dataset.imageWidth = String(nextW);
          }
          function onUp() {
            handle.classList.remove("dragging");
            document.removeEventListener("pointermove", onMove);
            document.removeEventListener("pointerup", onUp);
            img.dispatchEvent(new CustomEvent("kejian-image-resized", { bubbles: true }));
          }
          document.addEventListener("pointermove", onMove);
          document.addEventListener("pointerup", onUp);
        });

        var tools = el("div", "wysiwyg-image-tools");
        [
          { label: "25%", val: 0.25 },
          { label: "50%", val: 0.5 },
          { label: "75%", val: 0.75 },
          { label: "100%", val: 1.0 },
          { label: "原始", val: null }
        ].forEach(function (preset) {
          var pbtn = el("button", "wysiwyg-img-btn", preset.label);
          pbtn.type = "button";
          pbtn.addEventListener("click", function (ev) {
            ev.preventDefault();
            ev.stopPropagation();
            if (preset.val === null) {
              img.style.width = "";
              delete block.dataset.imageWidth;
            } else {
              var maxW = Math.max(120, (block.clientWidth || 720) - 24);
              var target = Math.round(Math.max(80, maxW * preset.val));
              img.style.width = target + "px";
              block.dataset.imageWidth = String(target);
            }
            img.dispatchEvent(new CustomEvent("kejian-image-resized", { bubbles: true }));
          });
          tools.appendChild(pbtn);
        });

        stage.appendChild(img);
        stage.appendChild(handle);
        fig.appendChild(tools);
        fig.appendChild(stage);
      } else {
        block.dataset.imageSrcBlocked = src;
        var blocked = el("div", "wysiwyg-image-blocked", "已拦截非本地图片地址（仅允许 /storage/ 路径）");
        fig.appendChild(blocked);
      }
      var cap = el("figcaption", "wysiwyg-image-alt", alt);
      cap.setAttribute("contenteditable", "true");
      cap.setAttribute("data-placeholder", "图片说明…");
      fig.appendChild(cap);
      body.appendChild(fig);
    } else {
      var pContent = makeEditableContent(type, data.text || "", type === "p");
      if (type === "p") {
        pContent.setAttribute("data-placeholder", "输入 / 插入块，或直接键入 Markdown 语法…");
      } else {
        pContent.setAttribute("data-placeholder", "标题…");
      }
      body.appendChild(pContent);
    }

    block.appendChild(body);
    return block;
  }

  function buildTableTools() {
    var tools = el("div", "wysiwyg-table-tools");
    tools.setAttribute("contenteditable", "false");
    var defs = [
      { cmd: "add-row", label: "+行" },
      { cmd: "del-row", label: "-行" },
      { cmd: "add-col", label: "+列" },
      { cmd: "del-col", label: "-列" }
    ];
    for (var i = 0; i < defs.length; i++) {
      var b = el("button", "btn btn-sm", defs[i].label);
      b.setAttribute("type", "button");
      b.setAttribute("data-table-cmd", defs[i].cmd);
      tools.appendChild(b);
    }
    return tools;
  }

  function makeTableCell(tag, text) {
    var cell = el(tag);
    cell.setAttribute("contenteditable", "true");
    appendInlineNodes(cell, text || "");
    return cell;
  }

  function buildTableElement(headers, rows) {
    var hList = headers && headers.length ? headers : ["列 1", "列 2", "列 3"];
    var rList = rows && rows.length ? rows : [
      hList.map(function () { return ""; }),
      hList.map(function () { return ""; })
    ];
    var wrap = el("div", "wysiwyg-table-scroll");
    var table = el("table", "wysiwyg-table");
    var thead = el("thead");
    var htr = el("tr");
    for (var c = 0; c < hList.length; c++) {
      htr.appendChild(makeTableCell("th", hList[c]));
    }
    thead.appendChild(htr);
    table.appendChild(thead);

    var tbody = el("tbody");
    for (var r = 0; r < rList.length; r++) {
      var tr = el("tr");
      for (var j = 0; j < hList.length; j++) {
        tr.appendChild(makeTableCell("td", rList[r][j] || ""));
      }
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    wrap.appendChild(table);
    return wrap;
  }

  /* ---------------- 块 DOM 序列化 -> Markdown ---------------- */

  function serializeBlock(block) {
    var type = block.dataset.blockType || "p";
    var indent = parseInt(block.dataset.indent || "0", 10) || 0;
    var indentStr = repeatStr("  ", indent);
    var anchorSuffix = formatAnchorSuffix(block.dataset.d13Anchor || "");
    var content = block.querySelector(".wysiwyg-block-content");

    if (type === "divider") return "---";

    if (type === "code") {
      var langEl = block.querySelector(".wysiwyg-code-lang");
      var lang = langEl ? langEl.value.trim() : "";
      var codeText = content ? (content.textContent || "").replace(/\r\n/g, "\n").replace(/\u00a0/g, " ") : "";
      codeText = codeText.replace(/\n$/, "");
      return "```" + lang + "\n" + codeText + "\n```";
    }

    if (type === "image") {
      var src = block.dataset.imageSrc || block.dataset.imageSrcBlocked || "";
      var capEl = block.querySelector(".wysiwyg-image-alt");
      var alt = (capEl ? capEl.textContent : block.dataset.imageAlt || "")
        .replace(/[\]\r\n]/g, "")
        .trim();
      var widthNum = parseInt(block.dataset.imageWidth || "", 10);
      if (!src) return "";
      if (!isNaN(widthNum) && widthNum >= 80 && widthNum <= 1600) {
        var escAttr = function (v) {
          return String(v).replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;");
        };
        var altPart = alt ? ' alt="' + escAttr(alt) + '"' : "";
        return '<img src="' + escAttr(src) + '"' + altPart + ' width="' + widthNum + '">';
      }
      return "![" + alt + "](" + src + ")";
    }

    if (type === "table") {
      var table = block.querySelector("table");
      if (!table) return "";
      var ths = table.querySelectorAll("thead th");
      if (!ths.length) return "";
      var hRow = [];
      var sepRow = [];
      for (var c = 0; c < ths.length; c++) {
        hRow.push(escapeTableCell(serializeInlineChildren(ths[c])));
        sepRow.push("---");
      }
      var lines = ["| " + hRow.join(" | ") + " |", "| " + sepRow.join(" | ") + " |"];
      var trs = table.querySelectorAll("tbody tr");
      for (var r = 0; r < trs.length; r++) {
        var tds = trs[r].querySelectorAll("td");
        var cells = [];
        for (var j = 0; j < ths.length; j++) {
          cells.push(escapeTableCell(tds[j] ? serializeInlineChildren(tds[j]) : ""));
        }
        lines.push("| " + cells.join(" | ") + " |");
      }
      return lines.join("\n");
    }

    if (type === "quote") {
      var qTxt = content ? serializeInlineChildren(content) : "";
      return qTxt
        .split("\n")
        .map(function (ln) { return ln ? "> " + ln : ">"; })
        .join("\n");
    }

    if (type === "callout") {
      var cType = (block.dataset.calloutType || "NOTE").toUpperCase();
      var cTxt = content ? serializeInlineChildren(content) : "";
      if (!cTxt) return "> [!" + cType + "]";
      return (
        "> [!" + cType + "]\n" +
        cTxt
          .split("\n")
          .map(function (ln) { return ln ? "> " + ln : ">"; })
          .join("\n")
      );
    }

    var text = content ? serializeInlineChildren(content).replace(/\n/g, " ") : "";

    if (type === "h1" || type === "h2" || type === "h3" || type === "h4") {
      var lvl = parseInt(type.charAt(1), 10);
      return repeatStr("#", lvl) + " " + text + anchorSuffix;
    }

    if (type === "todo") {
      var checked = block.dataset.checked === "true";
      return indentStr + "- [" + (checked ? "x" : " ") + "] " + text + anchorSuffix;
    }

    if (type === "time_entry") {
      var tokenEl = block.querySelector(".wysiwyg-time-token");
      var token = tokenEl ? (tokenEl.textContent || "").trim() : defaultTimeSpanToken();
      if (!token) token = defaultTimeSpanToken();
      return indentStr + "- @time " + token + (text ? " " + text : "") + anchorSuffix;
    }

    if (type === "bullet") {
      return indentStr + "- " + text + anchorSuffix;
    }

    if (type === "ordered") {
      var ordMarker = block.querySelector(".wysiwyg-ord-marker");
      var numStr = ordMarker ? (ordMarker.textContent || "1.").replace(/\D/g, "") : "1";
      return indentStr + (numStr || "1") + ". " + text + anchorSuffix;
    }

    return text + anchorSuffix;
  }

  function isListType(type) {
    return type === "bullet" || type === "ordered" || type === "todo" || type === "time_entry";
  }

  function serializeCanvas(state) {
    var blocks = getBlocks(state);
    if (blocks.length === 0) return "";
    if (
      blocks.length === 1 &&
      (blocks[0].dataset.blockType || "p") === "p" &&
      !blocks[0].dataset.d13Anchor
    ) {
      var only = serializeBlock(blocks[0]);
      if (!only.trim()) return "";
    }
    var out = "";
    var prevType = "";
    for (var i = 0; i < blocks.length; i++) {
      var type = blocks[i].dataset.blockType || "p";
      var serialized = serializeBlock(blocks[i]);
      if (i > 0) {
        if (isListType(type) && prevType === type) {
          out += "\n";
        } else {
          out += "\n\n";
        }
      }
      out += serialized;
      prevType = type;
    }
    return out;
  }

  function getBlocks(state) {
    var out = [];
    var kids = state.canvas.children;
    for (var i = 0; i < kids.length; i++) {
      if (kids[i].classList && kids[i].classList.contains("wysiwyg-block")) {
        out.push(kids[i]);
      }
    }
    return out;
  }

  function renumberOrderedLists(state) {
    var blocks = getBlocks(state);
    var counters = {};
    for (var i = 0; i < blocks.length; i++) {
      var b = blocks[i];
      var type = b.dataset.blockType || "p";
      var indent = parseInt(b.dataset.indent || "0", 10) || 0;
      if (type === "ordered") {
        /* 清除更深层级的计数 */
        Object.keys(counters).forEach(function (k) {
          if (parseInt(k, 10) > indent) delete counters[k];
        });
        var next = (counters[indent] || 0) + 1;
        counters[indent] = next;
        var marker = b.querySelector(".wysiwyg-ord-marker");
        if (marker) marker.textContent = next + ".";
      } else if (type !== "bullet" && type !== "todo" && type !== "time_entry") {
        counters = {};
      }
    }
  }

  function ensureNonEmptyCanvas(state) {
    if (getBlocks(state).length === 0) {
      var p = createBlockElement(state, { type: "p", text: "", indent: 0, anchor: "" });
      state.canvas.appendChild(p);
    }
  }

  function renderMarkdownIntoCanvas(state, md) {
    clearNode(state.canvas);
    var parsed = parseMarkdownToBlocks(md);
    for (var i = 0; i < parsed.length; i++) {
      state.canvas.appendChild(createBlockElement(state, parsed[i]));
    }
    ensureNonEmptyCanvas(state);
    renumberOrderedLists(state);
  }

  /* ---------------- 光标与选区工具 ---------------- */

  function getCaretOffsetIn(root) {
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount) return 0;
    var range = sel.getRangeAt(0);
    if (!root.contains(range.startContainer)) return 0;
    var pre = range.cloneRange();
    pre.selectNodeContents(root);
    pre.setEnd(range.startContainer, range.startOffset);
    return pre.toString().length;
  }

  function setCaretOffsetIn(root, offset) {
    var remaining = Math.max(0, offset);
    var walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, null);
    var node = walker.nextNode();
    var lastText = null;
    while (node) {
      var len = node.nodeValue.length;
      if (remaining <= len) {
        var r = document.createRange();
        r.setStart(node, remaining);
        r.collapse(true);
        var sel = window.getSelection();
        if (sel) {
          sel.removeAllRanges();
          sel.addRange(r);
        }
        return;
      }
      remaining -= len;
      lastText = node;
      node = walker.nextNode();
    }
    var range = document.createRange();
    if (lastText) {
      range.setStart(lastText, lastText.nodeValue.length);
    } else {
      range.selectNodeContents(root);
    }
    range.collapse(false);
    var sel2 = window.getSelection();
    if (sel2) {
      sel2.removeAllRanges();
      sel2.addRange(range);
    }
  }

  function focusEditable(editable, atEnd) {
    if (!editable) return;
    editable.focus();
    var len = (editable.textContent || "").length;
    setCaretOffsetIn(editable, atEnd ? len : 0);
  }

  function getActiveEditable(state) {
    var sel = window.getSelection();
    if (sel && sel.rangeCount) {
      var node = sel.anchorNode;
      if (node) {
        if (node.nodeType === 3) node = node.parentNode;
        if (node && node.closest) {
          var ed = node.closest("[contenteditable='true']");
          if (ed && state.canvas.contains(ed)) return ed;
        }
      }
    }
    var active = document.activeElement;
    if (active && state.canvas.contains(active) && active.isContentEditable) {
      return active;
    }
    return null;
  }

  function getBlockFromNode(state, node) {
    if (!node) return null;
    var elNode = node.nodeType === 3 ? node.parentNode : node;
    if (!elNode || !elNode.closest) return null;
    var block = elNode.closest(".wysiwyg-block");
    return block && state.canvas.contains(block) ? block : null;
  }

  function getActiveBlock(state) {
    var ed = getActiveEditable(state);
    if (ed) return getBlockFromNode(state, ed);
    if (state.lastBlock && state.canvas.contains(state.lastBlock)) return state.lastBlock;
    var blocks = getBlocks(state);
    return blocks[0] || null;
  }

  function getPrimaryEditable(block) {
    if (!block) return null;
    var type = block.dataset.blockType || "p";
    if (type === "table") {
      return block.querySelector("tbody td, thead th");
    }
    if (type === "image") {
      return block.querySelector(".wysiwyg-image-alt");
    }
    return block.querySelector(".wysiwyg-block-content");
  }

  function isAtVisualBoundary(editable, toTop) {
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || !sel.isCollapsed) return false;
    var range = sel.getRangeAt(0);
    if (!editable.contains(range.startContainer)) return false;

    var off = getCaretOffsetIn(editable);
    var total = (editable.textContent || "").length;
    if (toTop && off === 0) return true;
    if (!toTop && off >= total) return true;

    var rects = range.getClientRects();
    var box = editable.getBoundingClientRect();
    if (!rects || !rects.length || !box.height) return false;
    var r = rects[0];
    var lineH = Math.max(14, r.height || 18);
    if (toTop) return r.top - box.top < lineH * 0.65;
    return box.bottom - r.bottom < lineH * 0.65;
  }

  /* ---------------- 同步 & 撤销/重做栈 ---------------- */

  function syncToTextarea(state) {
    if (state.syncTimer) {
      window.clearTimeout(state.syncTimer);
      state.syncTimer = null;
    }
    if (!state.textarea) return;
    state.textarea.value = serializeCanvas(state);
  }

  function scheduleSync(state) {
    if (!state.isRestoring) state.dirty = true;
    if (state.syncTimer) window.clearTimeout(state.syncTimer);
    state.syncTimer = window.setTimeout(function () {
      state.syncTimer = null;
      if (state.textarea && state.root.getAttribute("data-mode") === "wysiwyg") {
        state.textarea.value = serializeCanvas(state);
      }
    }, SYNC_DEBOUNCE_MS);
  }

  function captureSnapshot(state) {
    var md = serializeCanvas(state);
    var blocks = getBlocks(state);
    var active = getActiveBlock(state);
    var blockIdx = active ? blocks.indexOf(active) : 0;
    if (blockIdx < 0) blockIdx = 0;
    var ed = active ? getPrimaryEditable(active) : null;
    var caret = ed ? getCaretOffsetIn(ed) : 0;
    return { md: md, blockIdx: blockIdx, caret: caret };
  }

  function resetHistory(state) {
    state.undoStack = [captureSnapshot(state)];
    state.redoStack = [];
    updateToolbarState(state);
  }

  function pushUndo(state, immediate) {
    if (state.isRestoring || state.suppressUndo) return;
    state.dirty = true;
    if (!immediate) {
      if (state.undoTimer) window.clearTimeout(state.undoTimer);
      state.undoTimer = window.setTimeout(function () {
        state.undoTimer = null;
        pushUndo(state, true);
      }, UNDO_DEBOUNCE_MS);
      return;
    }
    if (state.undoTimer) {
      window.clearTimeout(state.undoTimer);
      state.undoTimer = null;
    }
    var snap = captureSnapshot(state);
    var top = state.undoStack[state.undoStack.length - 1];
    if (top && top.md === snap.md) return;
    state.undoStack.push(snap);
    if (state.undoStack.length > MAX_UNDO) {
      state.undoStack.shift();
    }
    state.redoStack = [];
    updateToolbarState(state);
  }

  function applySnapshot(state, snap) {
    if (!snap) return;
    state.isRestoring = true;
    hideAllPopovers(state);
    renderMarkdownIntoCanvas(state, snap.md);
    if (state.textarea) state.textarea.value = snap.md;
    var blocks = getBlocks(state);
    var target = blocks[Math.min(snap.blockIdx, blocks.length - 1)];
    if (target) {
      state.lastBlock = target;
      var ed = getPrimaryEditable(target);
      if (ed) {
        ed.focus();
        setCaretOffsetIn(ed, snap.caret || 0);
      }
    }
    state.isRestoring = false;
    updateToolbarState(state);
  }

  function doUndo(state) {
    if (state.undoTimer) {
      window.clearTimeout(state.undoTimer);
      state.undoTimer = null;
      var curSnap = captureSnapshot(state);
      var lastTop = state.undoStack[state.undoStack.length - 1];
      if (!lastTop || lastTop.md !== curSnap.md) {
        state.undoStack.push(curSnap);
        if (state.undoStack.length > MAX_UNDO) state.undoStack.shift();
      }
    }
    if (state.undoStack.length <= 1) return;
    var current = state.undoStack.pop();
    state.redoStack.push(current);
    applySnapshot(state, state.undoStack[state.undoStack.length - 1]);
  }

  function doRedo(state) {
    if (!state.redoStack.length) return;
    var next = state.redoStack.pop();
    state.undoStack.push(next);
    applySnapshot(state, next);
  }

  /* ---------------- 内联格式与格式刷 ---------------- */

  var MARK_MAP = {
    bold: "STRONG",
    italic: "EM",
    underline: "U",
    strike: "DEL",
    code: "CODE"
  };

  function matchesTag(node, tagUpper) {
    if (!node || node.nodeType !== 1) return false;
    var t = node.tagName.toUpperCase();
    if (tagUpper === "STRONG") return t === "STRONG" || t === "B";
    if (tagUpper === "EM") return t === "EM" || t === "I";
    if (tagUpper === "DEL") return t === "DEL" || t === "S" || t === "STRIKE";
    return t === tagUpper;
  }

  function findMarkAncestor(node, stopAt, tagUpper) {
    var cur = node && node.nodeType === 3 ? node.parentNode : node;
    while (cur && cur !== stopAt) {
      if (matchesTag(cur, tagUpper)) return cur;
      cur = cur.parentNode;
    }
    return null;
  }

  function getActiveMarks(state) {
    var flags = { bold: false, italic: false, underline: false, strike: false, code: false };
    var ed = getActiveEditable(state);
    if (!ed) return flags;
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount) return flags;
    var node = sel.getRangeAt(0).startContainer;
    if (!ed.contains(node)) return flags;
    Object.keys(MARK_MAP).forEach(function (k) {
      if (findMarkAncestor(node, ed, MARK_MAP[k])) flags[k] = true;
    });
    return flags;
  }

  function unwrapElement(node) {
    var parent = node.parentNode;
    if (!parent) return;
    while (node.firstChild) parent.insertBefore(node.firstChild, node);
    parent.removeChild(node);
  }

  function stripNestedTag(root, tagUpper) {
    var nodes = [];
    var walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, null);
    var n = walker.nextNode();
    while (n) {
      if (matchesTag(n, tagUpper)) nodes.push(n);
      n = walker.nextNode();
    }
    for (var i = nodes.length - 1; i >= 0; i--) {
      unwrapElement(nodes[i]);
    }
  }

  function splitAncestorAroundRange(anc, range, tagUpper) {
    var beforeRange = document.createRange();
    beforeRange.setStart(anc, 0);
    beforeRange.setEnd(range.startContainer, range.startOffset);

    var afterRange = document.createRange();
    afterRange.setStart(range.endContainer, range.endOffset);
    afterRange.setEnd(anc, anc.childNodes.length);

    var hasBefore = beforeRange.toString().length > 0;
    var hasAfter = afterRange.toString().length > 0;
    var beforeFrag = hasBefore ? beforeRange.cloneContents() : null;
    var midFrag = range.cloneContents();
    var afterFrag = hasAfter ? afterRange.cloneContents() : null;
    stripNestedTag(midFrag, tagUpper);

    var parent = anc.parentNode;
    if (!parent) return null;

    var tagName = tagUpper.toLowerCase();
    if (beforeFrag && beforeFrag.childNodes.length) {
      var bWrap = document.createElement(tagName);
      if (tagUpper === "CODE") bWrap.className = "wysiwyg-inline-code";
      bWrap.appendChild(beforeFrag);
      parent.insertBefore(bWrap, anc);
    }

    var markerStart = document.createTextNode("");
    var markerEnd = document.createTextNode("");
    parent.insertBefore(markerStart, anc);
    parent.insertBefore(midFrag, anc);
    parent.insertBefore(markerEnd, anc);

    if (afterFrag && afterFrag.childNodes.length) {
      var aWrap = document.createElement(tagName);
      if (tagUpper === "CODE") aWrap.className = "wysiwyg-inline-code";
      aWrap.appendChild(afterFrag);
      parent.insertBefore(aWrap, anc);
    }

    parent.removeChild(anc);

    var newRange = document.createRange();
    newRange.setStartAfter(markerStart);
    newRange.setEndBefore(markerEnd);
    markerStart.parentNode.removeChild(markerStart);
    markerEnd.parentNode.removeChild(markerEnd);
    return newRange;
  }

  function toggleInlineMark(state, markKey, forceState) {
    var tagUpper = MARK_MAP[markKey];
    if (!tagUpper) return;
    var ed = getActiveEditable(state);
    if (!ed) return;
    var block = getBlockFromNode(state, ed);
    if (block && block.dataset.blockType === "code") return;

    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || sel.isCollapsed) return;
    var range = sel.getRangeAt(0);
    if (!ed.contains(range.startContainer) || !ed.contains(range.endContainer)) return;

    var startAnc = findMarkAncestor(range.startContainer, ed, tagUpper);
    var endAnc = findMarkAncestor(range.endContainer, ed, tagUpper);
    var already = Boolean(startAnc && startAnc === endAnc);
    var wantOn = typeof forceState === "boolean" ? forceState : !already;

    if (wantOn === already) return;

    if (!wantOn && already) {
      var unwrappedRange = splitAncestorAroundRange(startAnc, range, tagUpper);
      if (unwrappedRange) {
        sel.removeAllRanges();
        sel.addRange(unwrappedRange);
      }
    } else {
      var frag = range.extractContents();
      stripNestedTag(frag, tagUpper);
      var wrapper = document.createElement(tagUpper.toLowerCase());
      if (tagUpper === "CODE") wrapper.className = "wysiwyg-inline-code";
      wrapper.appendChild(frag);
      range.insertNode(wrapper);
      var selectRange = document.createRange();
      selectRange.selectNodeContents(wrapper);
      sel.removeAllRanges();
      sel.addRange(selectRange);
    }

    ed.normalize();
    pushUndo(state, true);
    scheduleSync(state);
    updateToolbarState(state);
    updateBubble(state);
  }

  function clearAllMarksInSelection(state) {
    Object.keys(MARK_MAP).forEach(function (k) {
      toggleInlineMark(state, k, false);
    });
  }

  function activateFormatPainter(state) {
    if (state.formatPainter) {
      state.formatPainter = null;
      state.canvas.classList.remove("format-painter-active");
      updateToolbarState(state);
      return;
    }
    var flags = getActiveMarks(state);
    state.formatPainter = flags;
    state.canvas.classList.add("format-painter-active");
    updateToolbarState(state);
    toast("格式刷已激活：拖选目标文字应用格式，按 Esc 退出");
  }

  function applyFormatPainterIfArmed(state) {
    if (!state.formatPainter) return;
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || sel.isCollapsed) return;
    var ed = getActiveEditable(state);
    if (!ed) return;
    var flags = state.formatPainter;
    state.formatPainter = null;
    state.canvas.classList.remove("format-painter-active");
    clearAllMarksInSelection(state);
    Object.keys(MARK_MAP).forEach(function (k) {
      if (flags[k]) toggleInlineMark(state, k, true);
    });
    updateToolbarState(state);
  }

  /* ---------------- 块转换与插入 ---------------- */

  function convertBlockType(state, block, newType, options) {
    if (!block) return null;
    var curType = block.dataset.blockType || "p";
    var opts = options || {};
    var anchor = block.dataset.d13Anchor || "";
    var indent = isListType(newType) ? parseInt(block.dataset.indent || "0", 10) || 0 : 0;
    var text = "";

    var content = block.querySelector(".wysiwyg-block-content");
    if (content) {
      if (curType === "code") {
        text = (content.textContent || "").replace(/\r?\n/g, " ");
      } else {
        text = serializeInlineChildren(content);
      }
    }
    if (typeof opts.text === "string") text = opts.text;

    var data = {
      type: newType,
      text: newType === "code" ? text.replace(/\u00a0/g, " ") : text,
      indent: indent,
      anchor: anchor,
      checked: typeof opts.checked === "boolean" ? opts.checked : (curType === "todo" && block.dataset.checked === "true"),
      spanToken: opts.spanToken || (block.querySelector(".wysiwyg-time-token") || {}).textContent || defaultTimeSpanToken(),
      lang: opts.lang || (block.querySelector(".wysiwyg-code-lang") || {}).value || "",
      calloutType: opts.calloutType || block.dataset.calloutType || "NOTE",
      headers: opts.headers,
      rows: opts.rows,
      src: opts.src,
      alt: opts.alt
    };

    var next = createBlockElement(state, data);
    block.parentNode.replaceChild(next, block);
    state.lastBlock = next;
    renumberOrderedLists(state);
    pushUndo(state, true);
    scheduleSync(state);
    if (!opts.noFocus) {
      var ed = getPrimaryEditable(next);
      if (ed) focusEditable(ed, opts.focusEnd !== false);
    }
    updateToolbarState(state);
    return next;
  }

  function insertBlockAfter(state, refBlock, data, focus) {
    var next = createBlockElement(state, data);
    if (refBlock && refBlock.parentNode === state.canvas) {
      state.canvas.insertBefore(next, refBlock.nextSibling);
    } else {
      state.canvas.appendChild(next);
    }
    state.lastBlock = next;
    renumberOrderedLists(state);
    pushUndo(state, true);
    scheduleSync(state);
    if (focus !== false) {
      var ed = getPrimaryEditable(next);
      if (ed) focusEditable(ed, false);
    }
    updateToolbarState(state);
    return next;
  }

  function duplicateBlock(state, block) {
    if (!block) return;
    var md = serializeBlock(block);
    var parsed = parseMarkdownToBlocks(md);
    if (!parsed.length) return;
    var item = parsed[0];
    /* 复制块必须清除 D13 锚点，避免出现重复唯一键 */
    item.anchor = "";
    insertBlockAfter(state, block, item, true);
  }

  function deleteBlock(state, block) {
    if (!block) return;
    var prev = block.previousElementSibling;
    var next = block.nextElementSibling;
    block.parentNode.removeChild(block);
    ensureNonEmptyCanvas(state);
    renumberOrderedLists(state);
    pushUndo(state, true);
    scheduleSync(state);
    var target = prev || next || getBlocks(state)[0];
    if (target) {
      state.lastBlock = target;
      var ed = getPrimaryEditable(target);
      if (ed) focusEditable(ed, Boolean(prev));
    }
    updateToolbarState(state);
  }

  function moveBlock(state, block, delta) {
    if (!block) return;
    if (delta < 0 && block.previousElementSibling) {
      state.canvas.insertBefore(block, block.previousElementSibling);
    } else if (delta > 0 && block.nextElementSibling) {
      state.canvas.insertBefore(block.nextElementSibling, block);
    } else {
      return;
    }
    renumberOrderedLists(state);
    pushUndo(state, true);
    scheduleSync(state);
    var ed = getPrimaryEditable(block);
    if (ed) ed.focus();
  }

  function indentBlock(state, block, delta) {
    if (!block) return;
    var type = block.dataset.blockType || "p";
    if (!isListType(type)) return;
    var cur = parseInt(block.dataset.indent || "0", 10) || 0;
    var next = Math.max(0, Math.min(MAX_INDENT, cur + delta));
    if (next === cur) return;
    applyIndent(block, next);
    renumberOrderedLists(state);
    pushUndo(state, true);
    scheduleSync(state);
  }

  /* ---------------- 表格增删行列 & 单元格跳转 ---------------- */

  function handleTableCommand(state, block, cmd) {
    var table = block.querySelector("table");
    if (!table) return;
    var theadRow = table.querySelector("thead tr");
    var tbody = table.querySelector("tbody");
    if (!theadRow || !tbody) return;
    var colCount = theadRow.children.length;
    var focusTarget = null;

    if (cmd === "add-row") {
      var tr = el("tr");
      for (var i = 0; i < colCount; i++) {
        tr.appendChild(makeTableCell("td", ""));
      }
      tbody.appendChild(tr);
      focusTarget = tr.firstElementChild;
    } else if (cmd === "del-row") {
      if (tbody.children.length <= 1) {
        toast("至少保留 1 行数据");
        return;
      }
      tbody.removeChild(tbody.lastElementChild);
    } else if (cmd === "add-col") {
      var th = makeTableCell("th", "列 " + (colCount + 1));
      theadRow.appendChild(th);
      var rows = tbody.children;
      for (var r = 0; r < rows.length; r++) {
        rows[r].appendChild(makeTableCell("td", ""));
      }
      focusTarget = th;
    } else if (cmd === "del-col") {
      if (colCount <= 1) {
        toast("至少保留 1 列");
        return;
      }
      theadRow.removeChild(theadRow.lastElementChild);
      var bRows = tbody.children;
      for (var j = 0; j < bRows.length; j++) {
        if (bRows[j].lastElementChild) {
          bRows[j].removeChild(bRows[j].lastElementChild);
        }
      }
    }

    pushUndo(state, true);
    scheduleSync(state);
    if (focusTarget) focusEditable(focusTarget, false);
  }

  function stepTableCell(state, cell, backward) {
    var table = cell.closest("table");
    if (!table) return;
    var all = table.querySelectorAll("thead th, tbody td");
    var list = Array.prototype.slice.call(all);
    var idx = list.indexOf(cell);
    if (idx === -1) return;
    var targetIdx = backward ? idx - 1 : idx + 1;
    if (targetIdx >= 0 && targetIdx < list.length) {
      focusEditable(list[targetIdx], false);
      return;
    }
    if (!backward) {
      var block = getBlockFromNode(state, table);
      if (block) handleTableCommand(state, block, "add-row");
    }
  }

  /* ---------------- 在线 Markdown 快捷触发 ---------------- */

  function checkBlockPrefixShortcut(state, block, ed) {
    var type = block.dataset.blockType || "p";
    if (type !== "p" && type !== "bullet") return false;
    var caret = getCaretOffsetIn(ed);
    var fullText = (ed.textContent || "").replace(/[\u00a0\u3000]/g, " ");
    var before = fullText.slice(0, caret);
    var rest = fullText.slice(caret);

    if (type === "bullet") {
      var teMatch = before.match(/^[@＠]time\s+(\S+)\s$/);
      if (teMatch) {
        convertBlockType(state, block, "time_entry", { spanToken: teMatch[1], text: rest, focusEnd: false });
        return true;
      }
      return false;
    }

    var m;
    if ((m = before.match(/^([#＃]{1,4}) $/))) {
      convertBlockType(state, block, "h" + m[1].length, { text: rest, focusEnd: false });
      return true;
    }
    if (before === "- " || before === "* " || before === "－ " || before === "— " || before === "—— " || before === "＊ " || before === "＋ ") {
      convertBlockType(state, block, "bullet", { text: rest, focusEnd: false });
      return true;
    }
    if (/^\d+[.。、．] $/.test(before)) {
      convertBlockType(state, block, "ordered", { text: rest, focusEnd: false });
      return true;
    }
    var todoSuppressed = block.dataset.todoSuppressed === "1";
    var todoPatterns = [
      { raw: "【】", checked: false },
      { raw: "【 】", checked: false },
      { raw: "【x】", checked: true },
      { raw: "【X】", checked: true }
    ];
    if (!todoSuppressed) {
      for (var tpi = 0; tpi < todoPatterns.length; tpi++) {
        var tp = todoPatterns[tpi];
        if (before.indexOf(tp.raw) === 0) {
          var afterRaw = before.slice(tp.raw.length);
          var hasSp = afterRaw === " ";
          var afterNoSp = afterRaw.indexOf(" ") === 0 ? afterRaw.slice(1) : afterRaw;
          var hasImmediateText = afterNoSp.length > 0;
          var nextTodoText = (hasSp ? "" : afterNoSp) + rest;
          var todoBlk = convertBlockType(state, block, "todo", {
            checked: tp.checked,
            text: nextTodoText,
            focusEnd: false
          });
          if (todoBlk) {
            todoBlk.dataset.todoShortcutRaw = tp.raw;
            todoBlk.dataset.todoConsumeSpace = (!hasSp && !hasImmediateText) ? "1" : "0";
            todoBlk.dataset.todoPristine = hasImmediateText ? "0" : "1";
            if (tp.raw === "【】" && !hasSp && !hasImmediateText) {
              todoBlk.dataset.todoConsumeLeftUntil = String(Date.now() + 250);
              todoBlk.dataset.todoConsumeLeftOffset = "0";
            }
            var todoEd = todoBlk.querySelector(".wysiwyg-block-content");
            if (todoEd && afterNoSp.length > 0) {
              setCaretOffsetIn(todoEd, afterNoSp.length);
            }
          }
          return true;
        }
      }
      var enTodo = before.match(/^(\[(?: |x|X)?\]) $/);
      if (enTodo) {
        var enChecked = enTodo[1].toLowerCase() === "[x]";
        var enBlk = convertBlockType(state, block, "todo", {
          checked: enChecked,
          text: rest,
          focusEnd: false
        });
        if (enBlk) {
          enBlk.dataset.todoShortcutRaw = enTodo[1];
          enBlk.dataset.todoConsumeSpace = "0";
        }
        return true;
      }
    }
    if (before === "> " || before === "＞ " || before === "》 ") {
      convertBlockType(state, block, "quote", { text: rest, focusEnd: false });
      return true;
    }
    if (before === "--- " || before === "——— " || before === "－－－ " || before === "＊＊＊ ") {
      convertBlockType(state, block, "divider", { text: "" });
      return true;
    }
    if ((m = before.match(/^(?:```|···|｀｀｀)([^\s]*)\s$/))) {
      convertBlockType(state, block, "code", { lang: m[1] || "", text: rest, focusEnd: false });
      return true;
    }
    return false;
  }

  function checkInlineShortcut(state, ed) {
    var block = getBlockFromNode(state, ed);
    if (block && block.dataset.blockType === "code") return false;
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || !sel.isCollapsed) return false;
    var node = sel.anchorNode;
    if (!node || node.nodeType !== 3 || !ed.contains(node)) return false;
    var off = sel.anchorOffset;
    var txt = node.nodeValue || "";
    var before = txt.slice(0, off);

    /* 完整手打 【【目标】】 或 （（目标）） 自动归一化为 [[目标]] */
    var wlMatch = before.match(/(?:【【([^】\n]{1,64})】】|（（([^）\n]{1,64})））)$/);
    if (wlMatch) {
      var wlTitle = (wlMatch[1] || wlMatch[2] || "").trim();
      if (wlTitle) {
        var wlIns = "[[" + wlTitle + "]]";
        var wlStart = off - wlMatch[0].length;
        node.nodeValue = txt.slice(0, wlStart) + wlIns + txt.slice(off);
        var wlR = document.createRange();
        wlR.setStart(node, wlStart + wlIns.length);
        wlR.collapse(true);
        sel.removeAllRanges();
        sel.addRange(wlR);
        return true;
      }
    }

    var rules = [
      { re: /\*\*([^*\n]+)\*\*$/, tag: "strong", cls: "" },
      { re: /＊＊([^＊\n]+)＊＊$/, tag: "strong", cls: "" },
      { re: /~~([^~\n]+)~~$/, tag: "del", cls: "" },
      { re: /～～([^～\n]+)～～$/, tag: "del", cls: "" },
      { re: /==([^=\n]+)==$/, tag: "mark", cls: "" },
      { re: /＝＝([^＝\n]+)＝＝$/, tag: "mark", cls: "" },
      { re: /`([^`\n]+)`$/, tag: "code", cls: "wysiwyg-inline-code" },
      { re: /｀([^｀\n]+)｀$/, tag: "code", cls: "wysiwyg-inline-code" },
      { re: /··([^·\n]+)··$/, tag: "code", cls: "wysiwyg-inline-code" },
      { re: /(^|[^*])\*([^*\s][^*\n]*)\*$/, tag: "em", cls: "", leadGroup: true }
    ];

    for (var i = 0; i < rules.length; i++) {
      var rule = rules[i];
      var m = before.match(rule.re);
      if (!m) continue;
      var inner = rule.leadGroup ? m[2] : m[1];
      var fullLen = rule.leadGroup ? m[0].length - m[1].length : m[0].length;
      var startIdx = off - fullLen;
      var head = txt.slice(0, startIdx);
      var tail = txt.slice(off);

      var parent = node.parentNode;
      if (head) parent.insertBefore(document.createTextNode(head), node);
      var formatted = el(rule.tag, rule.cls, inner);
      parent.insertBefore(formatted, node);
      var afterNode = document.createTextNode(tail || "\u200b");
      parent.insertBefore(afterNode, node);
      parent.removeChild(node);

      var nextRange = document.createRange();
      nextRange.setStart(afterNode, 0);
      nextRange.collapse(true);
      sel.removeAllRanges();
      sel.addRange(nextRange);
      return true;
    }
    return false;
  }

  /* ---------------- 浮层菜单（气泡 / 斜杠 / 块菜单） ---------------- */

  function positionPopover(pop, anchorRect, preferAbove) {
    if (!pop) return;
    pop.style.position = "fixed";
    pop.classList.remove("hidden");
    var popRect = pop.getBoundingClientRect();
    var vw = window.innerWidth;
    var vh = window.innerHeight;
    var left = Math.max(8, Math.min(vw - popRect.width - 8, anchorRect.left));
    var top;
    if (preferAbove) {
      top = anchorRect.top - popRect.height - 8;
      if (top < 8) top = Math.min(vh - popRect.height - 8, anchorRect.bottom + 8);
    } else {
      top = anchorRect.bottom + 6;
      if (top + popRect.height > vh - 8) {
        top = Math.max(8, anchorRect.top - popRect.height - 6);
      }
    }
    pop.style.left = Math.round(left) + "px";
    pop.style.top = Math.round(Math.max(8, top)) + "px";
  }

  function hideAllPopovers(state) {
    if (state.bubble) state.bubble.classList.add("hidden");
    if (state.slash) state.slash.classList.add("hidden");
    if (state.blockMenu) state.blockMenu.classList.add("hidden");
    state.slashState = null;
    state.menuBlock = null;
  }

  function buildBubbleContent(state) {
    if (!state.bubble) return;
    clearNode(state.bubble);
    var items = [
      { cmd: "bold", label: "B", title: "粗体 (Ctrl+B)" },
      { cmd: "italic", label: "I", title: "斜体 (Ctrl+I)" },
      { cmd: "underline", label: "U", title: "下划线 (Ctrl+U)" },
      { cmd: "strike", label: "S", title: "删除线 (Ctrl+Shift+S)" },
      { cmd: "code", label: "</>", title: "行内代码 (Ctrl+E)" },
      { cmd: "to-todo", label: "待办", title: "转为待办任务" }
    ];
    for (var i = 0; i < items.length; i++) {
      var b = el("button", "wysiwyg-bubble-btn", items[i].label);
      b.setAttribute("type", "button");
      b.setAttribute("data-bubble-cmd", items[i].cmd);
      b.setAttribute("title", items[i].title);
      state.bubble.appendChild(b);
    }
  }

  function updateBubble(state) {
    if (!state.bubble || state.root.getAttribute("data-mode") !== "wysiwyg") return;
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || sel.isCollapsed) {
      state.bubble.classList.add("hidden");
      return;
    }
    var range = sel.getRangeAt(0);
    var ed = getActiveEditable(state);
    if (!ed || !ed.contains(range.startContainer) || !ed.contains(range.endContainer)) {
      state.bubble.classList.add("hidden");
      return;
    }
    var block = getBlockFromNode(state, ed);
    if (!block || block.dataset.blockType === "code" || block.dataset.blockType === "image") {
      state.bubble.classList.add("hidden");
      return;
    }
    var rect = range.getBoundingClientRect();
    if (!rect || (!rect.width && !rect.height)) {
      state.bubble.classList.add("hidden");
      return;
    }
    var marks = getActiveMarks(state);
    var btns = state.bubble.querySelectorAll("[data-bubble-cmd]");
    for (var i = 0; i < btns.length; i++) {
      var c = btns[i].getAttribute("data-bubble-cmd");
      btns[i].classList.toggle("active", Boolean(marks[c]));
    }
    positionPopover(state.bubble, rect, true);
  }

  function getFilteredSlashCommands(query) {
    var q = (query || "").toLowerCase().trim();
    if (!q) return SLASH_COMMANDS.slice();
    return SLASH_COMMANDS.filter(function (cmd) {
      return (
        cmd.label.toLowerCase().indexOf(q) !== -1 ||
        cmd.id.toLowerCase().indexOf(q) !== -1 ||
        cmd.keys.toLowerCase().indexOf(q) !== -1 ||
        cmd.hint.toLowerCase().indexOf(q) !== -1
      );
    });
  }

  function renderSlashMenu(state) {
    if (!state.slash || !state.slashState) return;
    var list = getFilteredSlashCommands(state.slashState.query);
    if (!list.length) {
      state.slash.classList.add("hidden");
      return;
    }
    if (state.slashState.activeIdx >= list.length) state.slashState.activeIdx = 0;
    if (state.slashState.activeIdx < 0) state.slashState.activeIdx = list.length - 1;
    state.slashState.items = list;

    clearNode(state.slash);
    for (var i = 0; i < list.length; i++) {
      var item = list[i];
      var row = el("button", "wysiwyg-slash-item" + (i === state.slashState.activeIdx ? " active" : ""));
      row.setAttribute("type", "button");
      row.setAttribute("data-slash-id", item.id);
      row.appendChild(el("span", "wysiwyg-slash-icon", item.icon));
      row.appendChild(el("span", "wysiwyg-slash-label", item.label));
      row.appendChild(el("span", "wysiwyg-slash-hint", item.hint));
      state.slash.appendChild(row);
    }

    var sel = window.getSelection();
    var rect = sel && sel.rangeCount ? sel.getRangeAt(0).getBoundingClientRect() : state.slashState.block.getBoundingClientRect();
    if (!rect || (!rect.width && !rect.height)) rect = state.slashState.block.getBoundingClientRect();
    positionPopover(state.slash, rect, false);
  }

  function checkSlashTrigger(state, ed) {
    if (!state.slash) return;
    var block = getBlockFromNode(state, ed);
    if (!block) return;
    var type = block.dataset.blockType || "p";
    if (type === "code" || type === "table" || type === "image") {
      state.slash.classList.add("hidden");
      state.slashState = null;
      return;
    }
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || !sel.isCollapsed) return;
    var node = sel.anchorNode;
    if (!node || node.nodeType !== 3 || !ed.contains(node)) {
      state.slash.classList.add("hidden");
      state.slashState = null;
      return;
    }
    var off = sel.anchorOffset;
    var before = (node.nodeValue || "").slice(0, off);
    var m = before.match(/(?:^|\s)[\/、／]([^\s\/、／]{0,20})$/);
    if (!m) {
      state.slash.classList.add("hidden");
      state.slashState = null;
      return;
    }
    var query = m[1];
    var slashStart = off - query.length - 1;
    state.slashState = {
      block: block,
      ed: ed,
      textNode: node,
      slashStart: slashStart,
      endOffset: off,
      query: query,
      activeIdx: 0,
      items: []
    };
    renderSlashMenu(state);
  }

  function executeSlashCommand(state, cmdId) {
    var st = state.slashState;
    if (!st) return;
    var block = st.block;
    var textNode = st.textNode;
    var slashStart = st.slashStart;
    var endOffset = st.endOffset;

    if (textNode && textNode.parentNode) {
      var val = textNode.nodeValue || "";
      textNode.nodeValue = val.slice(0, slashStart) + val.slice(endOffset);
      var r = document.createRange();
      r.setStart(textNode, Math.min(slashStart, textNode.nodeValue.length));
      r.collapse(true);
      var sel = window.getSelection();
      if (sel) {
        sel.removeAllRanges();
        sel.addRange(r);
      }
    }

    state.slash.classList.add("hidden");
    state.slashState = null;

    var curText = serializeInlineChildren(getPrimaryEditable(block) || el("div")).trim();
    if (cmdId === "image") {
      state.pendingInsertAfter = block;
      if (state.fileInput) {
        state.fileInput.value = "";
        state.fileInput.click();
      } else {
        toast("未找到图片上传控件");
      }
      return;
    }
    if (cmdId === "table") {
      if (!curText && (block.dataset.blockType || "p") === "p") {
        convertBlockType(state, block, "table", {
          headers: ["列 1", "列 2", "列 3"],
          rows: [["", "", ""], ["", "", ""]]
        });
      } else {
        insertBlockAfter(state, block, {
          type: "table",
          headers: ["列 1", "列 2", "列 3"],
          rows: [["", "", ""], ["", "", ""]]
        }, true);
      }
      return;
    }
    if (cmdId === "divider") {
      if (!curText && (block.dataset.blockType || "p") === "p") {
        var div = convertBlockType(state, block, "divider", { noFocus: true });
        insertBlockAfter(state, div, { type: "p", text: "" }, true);
      } else {
        var d2 = insertBlockAfter(state, block, { type: "divider" }, false);
        insertBlockAfter(state, d2, { type: "p", text: "" }, true);
      }
      return;
    }
    if (cmdId === "time_entry") {
      convertBlockType(state, block, "time_entry", { spanToken: defaultTimeSpanToken() });
      return;
    }
    var templates = {
      mermaid: "flowchart LR\n  A[开始] --> B{判断}\n  B -->|是| C[执行]\n  B -->|否| D[结束]",
      dot: "digraph G {\n  rankdir=LR;\n  A [label=\"输入\"];\n  B [label=\"输出\"];\n  A -> B;\n}",
      plantuml: "@startuml\nAlice -> Bob: 你好\nBob --> Alice: 收到\n@enduml",
      svgbob: "+--------+     +--------+\n| Client | --> | Server |\n+--------+     +--------+",
      d2: "前端 -> 后端: API\n后端 -> 数据库: SQL",
      dbml: "Table notes {\n  id uuid [pk]\n  title varchar\n}\nTable tasks {\n  id uuid [pk]\n  note_id uuid [ref: > notes.id]\n}",
      wavedrom: "{\n  \"signal\": [\n    { \"name\": \"clk\", \"wave\": \"p......\" },\n    { \"name\": \"data\", \"wave\": \"x.34.5x\", \"data\": [\"A\", \"B\", \"C\"] }\n  ]\n}",
      echarts: "{\n  \"title\": { \"text\": \"本周工时统计\" },\n  \"xAxis\": { \"type\": \"category\", \"data\": [\"周一\", \"周二\", \"周三\"] },\n  \"yAxis\": { \"type\": \"value\" },\n  \"series\": [{ \"name\": \"小时\", \"type\": \"bar\", \"data\": [6.5, 8.0, 7.2] }]\n}",
      "vega-lite": "{\n  \"title\": \"模块耗时对比\",\n  \"data\": { \"values\": [\n    { \"模块\": \"笔记\", \"耗时\": 4.2 },\n    { \"模块\": \"排班\", \"耗时\": 3.1 }\n  ]},\n  \"mark\": \"bar\",\n  \"encoding\": {\n    \"x\": { \"field\": \"模块\", \"type\": \"nominal\" },\n    \"y\": { \"field\": \"耗时\", \"type\": \"quantitative\" }\n  }\n}",
      chart: "{\n  \"type\": \"gauge\",\n  \"title_text\": \"目标达成率\",\n  \"min\": 0,\n  \"max\": 100,\n  \"series_list\": [{ \"name\": \"完成度\", \"data\": [86] }]\n}",
      abc: "X:1\nT:小星星\nM:4/4\nL:1/4\nK:C\nC C G G | A A G2 |"
    };
    if (templates[cmdId]) {
      convertBlockType(state, block, "code", { lang: cmdId, text: templates[cmdId] });
      return;
    }
    convertBlockType(state, block, cmdId);
  }

  function openBlockMenu(state, block, handleEl) {
    if (!state.blockMenu) return;
    state.menuBlock = block;
    clearNode(state.blockMenu);

    var convTitle = el("div", "wysiwyg-menu-title", "转换块类型");
    state.blockMenu.appendChild(convTitle);
    var grid = el("div", "wysiwyg-menu-grid");
    var curType = block.dataset.blockType || "p";
    for (var i = 0; i < CONVERT_TYPES.length; i++) {
      var ct = CONVERT_TYPES[i];
      var cb = el("button", "wysiwyg-menu-chip" + (ct.id === curType ? " active" : ""), ct.label);
      cb.setAttribute("type", "button");
      cb.setAttribute("data-menu-convert", ct.id);
      grid.appendChild(cb);
    }
    state.blockMenu.appendChild(grid);

    state.blockMenu.appendChild(el("div", "wysiwyg-menu-sep"));

    var actions = [
      { id: "move-up", label: "↑ 上移" },
      { id: "move-down", label: "↓ 下移" },
      { id: "duplicate", label: "⧉ 复制块" },
      { id: "insert-below", label: "+ 下方插段" },
      { id: "delete", label: "✕ 删除块", danger: true }
    ];
    for (var j = 0; j < actions.length; j++) {
      var act = actions[j];
      var btn = el("button", "wysiwyg-menu-item" + (act.danger ? " danger" : ""), act.label);
      btn.setAttribute("type", "button");
      btn.setAttribute("data-menu-action", act.id);
      state.blockMenu.appendChild(btn);
    }

    positionPopover(state.blockMenu, handleEl.getBoundingClientRect(), false);
  }

  /* ---------------- 工具栏状态 & 命令 ---------------- */

  function updateToolbarState(state) {
    if (!state.toolbar) return;
    var active = getActiveBlock(state);
    var sel = state.toolbar.querySelector("select[data-cmd='block-type']");
    if (sel && active) {
      var t = active.dataset.blockType || "p";
      if (sel.querySelector("option[value='" + t + "']")) {
        sel.value = t;
      }
    }
    var marks = getActiveMarks(state);
    var markCmds = ["bold", "italic", "underline", "strike", "code"];
    for (var i = 0; i < markCmds.length; i++) {
      var mc = markCmds[i];
      var btn = state.toolbar.querySelector("[data-cmd='" + mc + "']");
      if (btn) btn.classList.toggle("active", Boolean(marks[mc]));
    }
    var fp = state.toolbar.querySelector("[data-cmd='format-painter']");
    if (fp) {
      fp.classList.toggle("active", Boolean(state.formatPainter));
      fp.setAttribute("aria-pressed", state.formatPainter ? "true" : "false");
    }
    var undoBtn = state.toolbar.querySelector("[data-cmd='undo']");
    if (undoBtn) undoBtn.disabled = state.undoStack.length <= 1;
    var redoBtn = state.toolbar.querySelector("[data-cmd='redo']");
    if (redoBtn) redoBtn.disabled = state.redoStack.length === 0;
  }

  function submitSaveForm(state) {
    syncToTextarea(state);
    if (!state.form) return;
    if (typeof state.form.requestSubmit === "function") {
      state.form.requestSubmit();
    } else {
      state.form.submit();
    }
  }

  function runToolbarCommand(state, cmd) {
    if (cmd === "bold" || cmd === "italic" || cmd === "underline" || cmd === "strike" || cmd === "code") {
      toggleInlineMark(state, cmd);
      return;
    }
    if (cmd === "undo") {
      doUndo(state);
      return;
    }
    if (cmd === "redo") {
      doRedo(state);
      return;
    }
    if (cmd === "format-painter") {
      activateFormatPainter(state);
      return;
    }
    if (cmd === "indent") {
      indentBlock(state, getActiveBlock(state), 1);
      return;
    }
    if (cmd === "outdent") {
      indentBlock(state, getActiveBlock(state), -1);
      return;
    }
    if (cmd === "insert-table") {
      var cur = getActiveBlock(state);
      insertBlockAfter(state, cur, {
        type: "table",
        headers: ["列 1", "列 2", "列 3"],
        rows: [["", "", ""], ["", "", ""]]
      }, true);
      return;
    }
    if (cmd === "insert-time") {
      var curT = getActiveBlock(state);
      insertBlockAfter(state, curT, {
        type: "time_entry",
        spanToken: defaultTimeSpanToken(),
        text: ""
      }, true);
      return;
    }
    if (cmd === "insert-image") {
      state.pendingInsertAfter = getActiveBlock(state);
      if (state.fileInput) {
        state.fileInput.value = "";
        state.fileInput.click();
      } else {
        toast("未找到图片上传控件");
      }
      return;
    }
    if (cmd === "save") {
      submitSaveForm(state);
    }
  }

  /* ---------------- D13 交互（任务勾选 + 一键计时） ---------------- */

  function handleTodoToggle(state, cb) {
    var block = getBlockFromNode(state, cb);
    if (!block) return;
    var checked = Boolean(cb.checked);
    block.dataset.checked = checked ? "true" : "false";
    block.classList.toggle("is-checked", checked);
    pushUndo(state, true);
    scheduleSync(state);

    var anchor = block.dataset.d13Anchor || "";
    var ref = lookupD13Ref(state, anchor);
    if (!ref || ref.entity_type !== "task" || !ref.entity_id) return;

    var url = buildTaskStatusUrl(state.taskStatusUrlTemplate, ref.entity_id);
    var params = new URLSearchParams();
    params.set("status", checked ? "done" : "todo");
    if (state.noteId) params.set("return_note", state.noteId);

    fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded;charset=UTF-8" },
      body: params.toString()
    })
      .then(function (resp) {
        if (!resp.ok) throw new Error("HTTP " + resp.status);
        ref.done = checked;
        toast(checked ? "已标记任务完成" : "已恢复为待办");
      })
      .catch(function (err) {
        cb.checked = !checked;
        block.dataset.checked = !checked ? "true" : "false";
        block.classList.toggle("is-checked", !checked);
        scheduleSync(state);
        toast("同步任务状态失败：" + err.message);
      });
  }

  function handleStartTimer(state, btn) {
    var block = getBlockFromNode(state, btn);
    if (!block) return;
    if (!state.timerUrl) {
      toast("未配置计时接口");
      return;
    }
    var content = block.querySelector(".wysiwyg-block-content");
    var desc = content ? (content.textContent || "").trim() : "";
    var anchor = block.dataset.d13Anchor || "";
    var ref = lookupD13Ref(state, anchor);

    var params = new URLSearchParams();
    params.set("description", desc || "笔记待办");
    if (ref && ref.entity_type === "task" && ref.entity_id) {
      params.set("task_id", ref.entity_id);
    }

    btn.disabled = true;
    fetch(state.timerUrl, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded;charset=UTF-8" },
      body: params.toString()
    })
      .then(function (resp) {
        if (!resp.ok) throw new Error("HTTP " + resp.status);
        toast("已开始计时：" + (desc || "笔记待办"));
      })
      .catch(function (err) {
        toast("启动计时失败：" + err.message);
      })
      .then(function () {
        btn.disabled = false;
      });
  }

  /* ---------------- 图片上传 ---------------- */

  function extractUploadUrl(txt) {
    var raw = String(txt || "").trim();
    if (!raw) return "";
    if (raw.charAt(0) === "{") {
      try {
        var obj = JSON.parse(raw);
        if (typeof obj.url === "string") return obj.url;
        if (typeof obj.path === "string") return obj.path;
        if (typeof obj.src === "string") return obj.src;
        if (obj.data && typeof obj.data.url === "string") return obj.data.url;
      } catch (_err) {
        return "";
      }
    }
    return raw;
  }

  function uploadAndInsertImage(state, file, afterBlock) {
    if (!file) return;
    if (!state.imageUploadUrl) {
      toast("未配置图片上传地址");
      return;
    }
    if (file.size > 8 * 1024 * 1024) {
      toast("图片不能超过 8 MiB");
      return;
    }
    var alt = String(file.name || "image").replace(/[\]\r\n]/g, "");
    toast("正在上传图片…");
    file
      .arrayBuffer()
      .then(function (buf) {
        return fetch(state.imageUploadUrl, {
          method: "POST",
          credentials: "same-origin",
          headers: { "Content-Type": "application/octet-stream" },
          body: buf
        });
      })
      .then(function (resp) {
        return resp.text().then(function (txt) {
          if (!resp.ok) throw new Error(txt || "HTTP " + resp.status);
          return extractUploadUrl(txt);
        });
      })
      .then(function (url) {
        if (!safeImageSrc(url)) {
          throw new Error("服务器返回了不受信任的图片路径");
        }
        var ref = afterBlock && afterBlock.parentNode === state.canvas ? afterBlock : getActiveBlock(state);
        var imgBlock = insertBlockAfter(state, ref, { type: "image", src: url, alt: alt }, false);
        insertBlockAfter(state, imgBlock, { type: "p", text: "" }, true);
        toast("图片已插入");
      })
      .catch(function (err) {
        toast("图片上传失败：" + err.message);
      });
  }

  /* ---------------- 键盘导航（Enter / Backspace / Arrow / Tab） ---------------- */

  function handleEnterKey(state, block, ed, ev) {
    var type = block.dataset.blockType || "p";

    if (type === "time_entry" && ed.classList && ed.classList.contains("wysiwyg-time-token")) {
      ev.preventDefault();
      var descEd = block.querySelector(".wysiwyg-block-content");
      if (descEd) focusEditable(descEd, false);
      return;
    }

    if (type === "code") {
      ev.preventDefault();
      var selCode = window.getSelection();
      if (selCode && selCode.rangeCount) {
        var rCode = selCode.getRangeAt(0);
        rCode.deleteContents();
        var nl = document.createTextNode("\n");
        rCode.insertNode(nl);
        rCode.setStartAfter(nl);
        rCode.collapse(true);
        selCode.removeAllRanges();
        selCode.addRange(rCode);
        pushUndo(state, false);
        scheduleSync(state);
      }
      return;
    }

    if (type === "table") {
      if (ev.shiftKey) return;
      var cell = ed.closest("th, td");
      if (!cell) return;
      ev.preventDefault();
      var row = cell.parentNode;
      var colIdx = Array.prototype.indexOf.call(row.children, cell);
      var table = block.querySelector("table");
      var tbody = table ? table.querySelector("tbody") : null;
      if (row.parentNode.tagName.toUpperCase() === "THEAD" && tbody && tbody.children.length) {
        focusEditable(tbody.children[0].children[colIdx] || tbody.children[0].children[0], false);
      } else if (row.nextElementSibling) {
        focusEditable(row.nextElementSibling.children[colIdx] || row.nextElementSibling.children[0], false);
      } else {
        handleTableCommand(state, block, "add-row");
      }
      return;
    }

    if (ev.shiftKey) {
      /* Shift+Enter 块内换行 */
      if (type === "quote" || type === "callout" || type === "p") {
        ev.preventDefault();
        var selBr = window.getSelection();
        if (selBr && selBr.rangeCount) {
          var rBr = selBr.getRangeAt(0);
          rBr.deleteContents();
          var br = document.createElement("br");
          rBr.insertNode(br);
          var z = document.createTextNode("\u200b");
          br.parentNode.insertBefore(z, br.nextSibling);
          rBr.setStart(z, 0);
          rBr.collapse(true);
          selBr.removeAllRanges();
          selBr.addRange(rBr);
          pushUndo(state, false);
          scheduleSync(state);
        }
      }
      return;
    }

    ev.preventDefault();
    var rawText = (ed.textContent || "").replace(/\u200b/g, "").trim();

    /* 分割线与代码块围栏快捷触发 */
    if (type === "p") {
      if (/^(?:---+|___+|\*\*\*+)$/.test(rawText)) {
        var divBlock = convertBlockType(state, block, "divider", { noFocus: true });
        insertBlockAfter(state, divBlock, { type: "p", text: "" }, true);
        return;
      }
      var codeFence = rawText.match(/^```([A-Za-z0-9_+-]*)$/);
      if (codeFence) {
        convertBlockType(state, block, "code", { lang: codeFence[1] || "", text: "" });
        return;
      }
    }

    /* 空列表/待办项按 Enter 退回缩进或转为正文 */
    if (isListType(type) && !rawText) {
      var indent = parseInt(block.dataset.indent || "0", 10) || 0;
      if (indent > 0) {
        indentBlock(state, block, -1);
      } else {
        convertBlockType(state, block, "p", { text: "" });
      }
      return;
    }

    /* 拆分当前块内容（保留行内富文本标记） */
    var sel = window.getSelection();
    var afterText = "";
    if (sel && sel.rangeCount && ed.contains(sel.anchorNode)) {
      var r = sel.getRangeAt(0);
      r.deleteContents();
      if (ed.lastChild) {
        var tailRange = document.createRange();
        tailRange.setStart(r.startContainer, r.startOffset);
        tailRange.setEndAfter(ed.lastChild);
        var tailFrag = tailRange.extractContents();
        var tmp = el("div");
        tmp.appendChild(tailFrag);
        afterText = serializeInlineChildren(tmp);
      }
    }

    var nextType = "p";
    var nextIndent = 0;
    if (type === "bullet" || type === "ordered" || type === "todo") {
      nextType = type;
      nextIndent = parseInt(block.dataset.indent || "0", 10) || 0;
    }

    /* 新拆分出的块绝不复制 D13 锚点 */
    insertBlockAfter(state, block, {
      type: nextType,
      text: afterText,
      indent: nextIndent,
      checked: false,
      anchor: ""
    }, true);
  }

  function tryRestoreTodoBrackets(state, block, ed, ev, isForwardDelete) {
    if (!block || (block.dataset.blockType || "p") !== "todo") return false;
    var raw = block.dataset.todoShortcutRaw || "";
    if (!raw) return false;
    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || !sel.isCollapsed) return false;
    if (getCaretOffsetIn(ed) !== 0) return false;
    var isEmpty = !(ed.textContent || "");
    if (isForwardDelete && !isEmpty && block.dataset.todoPristine !== "1") return false;
    ev.preventDefault();
    var bodyRich = serializeInlineChildren(ed);
    var restored = convertBlockType(state, block, "p", {
      text: raw + bodyRich,
      focusEnd: false
    });
    if (restored) {
      restored.dataset.todoSuppressed = "1";
      var rEd = restored.querySelector(".wysiwyg-block-content");
      if (rEd) setCaretOffsetIn(rEd, raw.length);
    }
    return true;
  }

  function handleBackspaceKey(state, block, ed, ev) {
    if (tryRestoreTodoBrackets(state, block, ed, ev, false)) return;
    var type = block.dataset.blockType || "p";
    if (type === "table" || type === "image") return;

    var sel = window.getSelection();
    if (!sel || !sel.rangeCount || !sel.isCollapsed) return;
    var caret = getCaretOffsetIn(ed);
    if (caret !== 0) return;

    if (type === "code") {
      if (!(ed.textContent || "")) {
        ev.preventDefault();
        convertBlockType(state, block, "p", { text: "" });
      }
      return;
    }

    ev.preventDefault();

    if (type !== "p") {
      var indent = parseInt(block.dataset.indent || "0", 10) || 0;
      if (isListType(type) && indent > 0) {
        indentBlock(state, block, -1);
      } else {
        convertBlockType(state, block, "p", { focusEnd: false });
      }
      return;
    }

    var prev = block.previousElementSibling;
    if (!prev || !prev.classList.contains("wysiwyg-block")) return;
    var prevType = prev.dataset.blockType || "p";
    if (prevType === "divider" || prevType === "image") {
      prev.parentNode.removeChild(prev);
      pushUndo(state, true);
      scheduleSync(state);
      return;
    }
    if (prevType === "table" || prevType === "code") {
      var pEd = getPrimaryEditable(prev);
      if (pEd) focusEditable(pEd, true);
      return;
    }

    var prevEd = prev.querySelector(".wysiwyg-block-content");
    if (!prevEd) return;
    var joinOffset = (prevEd.textContent || "").length;
    if (!prev.dataset.d13Anchor && block.dataset.d13Anchor) {
      prev.dataset.d13Anchor = block.dataset.d13Anchor;
    }
    while (ed.firstChild) {
      prevEd.appendChild(ed.firstChild);
    }
    prevEd.normalize();
    block.parentNode.removeChild(block);
    state.lastBlock = prev;
    renumberOrderedLists(state);
    focusEditable(prevEd, false);
    setCaretOffsetIn(prevEd, joinOffset);
    pushUndo(state, true);
    scheduleSync(state);
  }

  function handleArrowNavigation(state, block, ed, dir, ev) {
    if (block.dataset.blockType === "table") return;
    if (!isAtVisualBoundary(ed, dir < 0)) return;
    var target = dir < 0 ? block.previousElementSibling : block.nextElementSibling;
    while (target && target.classList.contains("wysiwyg-block")) {
      var tEd = getPrimaryEditable(target);
      if (tEd) {
        ev.preventDefault();
        state.lastBlock = target;
        focusEditable(tEd, dir < 0);
        return;
      }
      target = dir < 0 ? target.previousElementSibling : target.nextElementSibling;
    }
  }

  /* ---------------- 模式切换 ---------------- */

  function setMode(state, mode, fromUser) {
    var nextMode = mode === "source" ? "source" : "wysiwyg";
    var curMode = state.root.getAttribute("data-mode") || "wysiwyg";

    if (fromUser && curMode !== nextMode) {
      if (nextMode === "source") {
        syncToTextarea(state);
        hideAllPopovers(state);
      } else {
        var md = state.textarea ? state.textarea.value : "";
        renderMarkdownIntoCanvas(state, md);
        resetHistory(state);
        hideAllPopovers(state);
      }
    }

    state.root.setAttribute("data-mode", nextMode);
    saveMode(nextMode);

    var btns = state.root.querySelectorAll("[data-editor-mode]");
    for (var i = 0; i < btns.length; i++) {
      var m = btns[i].getAttribute("data-editor-mode");
      var isOn = m === nextMode;
      btns[i].classList.toggle("active", isOn);
      btns[i].classList.toggle("is-active", isOn);
      btns[i].setAttribute("aria-pressed", isOn ? "true" : "false");
    }

    if (fromUser) {
      if (nextMode === "source" && state.textarea) {
        state.textarea.focus();
      } else if (nextMode === "wysiwyg") {
        var first = getBlocks(state)[0];
        var ed = first ? getPrimaryEditable(first) : null;
        if (ed) ed.focus();
      }
    }
  }

  /* ---------------- 事件绑定 ---------------- */

  function ensureCodeLangDatalist() {
    if (document.getElementById("kejian-code-lang-list")) return;
    var dl = document.createElement("datalist");
    dl.id = "kejian-code-lang-list";
    var langs = [
      "none", "rust", "python", "typescript", "tsx", "javascript", "jsx",
      "go", "c", "cpp", "csharp", "java", "kotlin", "swift", "zig",
      "ruby", "php", "lua", "dart", "scala", "haskell", "erlang", "r",
      "objective-c", "glsl", "sql", "bash", "powershell", "json", "toml",
      "yaml", "ini", "xml", "html", "css", "scss", "markdown", "latex",
      "dockerfile", "makefile", "cmake", "nginx", "diff", "graphql", "protobuf",
      "mermaid", "dot", "plantuml", "svgbob", "d2", "dbml", "wavedrom",
      "echarts", "vega-lite", "chart", "abc"
    ];
    for (var i = 0; i < langs.length; i++) {
      var opt = document.createElement("option");
      opt.value = langs[i];
      dl.appendChild(opt);
    }
    if (document.body) {
      document.body.appendChild(dl);
    }
  }

  function bindGlobalListeners() {
    ensureCodeLangDatalist();
    if (docListenersBound) return;
    docListenersBound = true;

    document.addEventListener("selectionchange", function () {
      if (!activeState || !document.body.contains(activeState.root)) return;
      if (activeState.root.getAttribute("data-mode") !== "wysiwyg") return;
      updateToolbarState(activeState);
      updateBubble(activeState);
    });

    document.addEventListener("mousedown", function (ev) {
      if (!activeState || !document.body.contains(activeState.root)) return;
      var t = ev.target;
      if (activeState.slash && !activeState.slash.classList.contains("hidden") && !activeState.slash.contains(t)) {
        activeState.slash.classList.add("hidden");
        activeState.slashState = null;
      }
      if (
        activeState.blockMenu &&
        !activeState.blockMenu.classList.contains("hidden") &&
        !activeState.blockMenu.contains(t) &&
        !(t.closest && t.closest(".wysiwyg-handle"))
      ) {
        activeState.blockMenu.classList.add("hidden");
        activeState.menuBlock = null;
      }
      if (
        activeState.wikilink &&
        !activeState.wikilink.classList.contains("hidden") &&
        !activeState.wikilink.contains(t)
      ) {
        activeState.wikilink.classList.add("hidden");
        activeState.wikiState = null;
      }
    });
  }

  function clearDragClasses(state) {
    var nodes = state.canvas.querySelectorAll(".is-dragging, .drop-before, .drop-after");
    for (var i = 0; i < nodes.length; i++) {
      nodes[i].classList.remove("is-dragging", "drop-before", "drop-after");
    }
  }

  function initRoot(root) {
    if (!root || root.dataset.kejianEditorInit === "1") return;
    root.dataset.kejianEditorInit = "1";

    var canvas = root.querySelector("#kejian-wysiwyg-canvas") || document.getElementById("kejian-wysiwyg-canvas");
    var textarea = root.querySelector("#kejian-note-body") || document.getElementById("kejian-note-body");
    if (!canvas || !textarea) return;

    var state = {
      root: root,
      canvas: canvas,
      textarea: textarea,
      dirty: false,
      suppressUndo: false,
      form: root.querySelector("#kejian-note-save-form") || document.getElementById("kejian-note-save-form"),
      toolbar: root.querySelector("#kejian-wysiwyg-toolbar") || document.getElementById("kejian-wysiwyg-toolbar"),
      bubble: root.querySelector("#kejian-wysiwyg-bubble") || document.getElementById("kejian-wysiwyg-bubble"),
      slash: root.querySelector("#kejian-wysiwyg-slash") || document.getElementById("kejian-wysiwyg-slash"),
      wikilink: root.querySelector("#kejian-wysiwyg-wikilink") || document.getElementById("kejian-wysiwyg-wikilink"),
      statusBar: root.querySelector("#kejian-wysiwyg-status") || document.getElementById("kejian-wysiwyg-status"),
      noteTitles: (function () {
        var elJson = root.querySelector("#kejian-note-titles") || document.getElementById("kejian-note-titles");
        if (!elJson) return [];
        try {
          var arr = JSON.parse(elJson.textContent || "[]");
          return Array.isArray(arr) ? arr : [];
        } catch (_e) {
          return [];
        }
      })(),
      wikiState: null,
      blockMenu: root.querySelector("#kejian-wysiwyg-block-menu") || document.getElementById("kejian-wysiwyg-block-menu"),
      fileInput: root.querySelector("#kejian-img-file-input") || document.getElementById("kejian-img-file-input"),
      noteId: root.getAttribute("data-note-id") || "",
      orgId: root.getAttribute("data-org-id") || "",
      imageUploadUrl: root.getAttribute("data-image-upload-url") || "",
      timerUrl: root.getAttribute("data-timer-url") || "",
      taskStatusUrlTemplate: root.getAttribute("data-task-status-url-template") || "",
      d13Refs: parseD13Refs(root),
      undoStack: [],
      redoStack: [],
      undoTimer: null,
      syncTimer: null,
      isRestoring: false,
      isComposing: false,
      formatPainter: null,
      slashState: null,
      menuBlock: null,
      dragBlock: null,
      dropPos: null,
      lastBlock: null,
      pendingInsertAfter: null
    };

    activeState = state;
    buildBubbleContent(state);
    renderMarkdownIntoCanvas(state, textarea.value || "");
    resetHistory(state);
    setMode(state, loadMode(), false);
    bindGlobalListeners();

    function updateStatusBar() {
      if (!state.statusBar) return;
      var blocks = getBlocks(state);
      var txt = (state.canvas.textContent || "").replace(/\s+/g, "");
      var todos = state.canvas.querySelectorAll("[data-block-type='todo']");
      var done = state.canvas.querySelectorAll("[data-block-type='todo'][data-checked='true']");
      state.statusBar.textContent =
        "字数 " + txt.length + " · 块 " + blocks.length + " · 待办 " + done.length + "/" + todos.length +
        " · 快捷：/ 或 、 命令 · [[ 或 【【 双链 · Ctrl+1/2/3/0";
    }

    function hideWikiMenu() {
      if (state.wikilink) state.wikilink.classList.add("hidden");
      state.wikiState = null;
    }

    function applyWikiTarget(title) {
      var ws = state.wikiState;
      if (!ws || !ws.node || !title) {
        hideWikiMenu();
        return;
      }
      var raw = ws.node.textContent || "";
      var before = raw.slice(0, ws.openAt);
      var after = raw.slice(ws.caretAt);
      var openSlice = raw.slice(ws.openAt, ws.caretAt);
      var trailing = ["】】", "】]", "]】", "））", "]]", "】", "）", "]"];
      for (var ti = 0; ti < trailing.length; ti++) {
        if (after.indexOf(trailing[ti]) === 0) {
          after = after.slice(trailing[ti].length);
          break;
        }
      }
      var ins = "[[" + title + "]]";
      ws.node.textContent = before + ins + after;
      var sel = window.getSelection();
      if (sel) {
        var r = document.createRange();
        r.setStart(ws.node, Math.min(ws.node.textContent.length, before.length + ins.length));
        r.collapse(true);
        sel.removeAllRanges();
        sel.addRange(r);
      }
      hideWikiMenu();
      pushUndo(state, true);
      scheduleSync(state);
      updateStatusBar();
    }

    function renderWikiMenu() {
      var ws = state.wikiState;
      var box = state.wikilink;
      if (!ws || !box) return;
      while (box.firstChild) box.removeChild(box.firstChild);
      var qLower = ws.query.toLowerCase();
      var items = state.noteTitles.filter(function (t) {
        return !qLower || String(t).toLowerCase().indexOf(qLower) !== -1;
      }).slice(0, 10);
      if (ws.query && items.every(function (t) { return String(t).toLowerCase() !== qLower; })) {
        items.push(ws.query);
      }
      ws.items = items;
      if (!items.length) {
        hideWikiMenu();
        return;
      }
      ws.activeIdx = ((ws.activeIdx % items.length) + items.length) % items.length;
      items.forEach(function (title, idx) {
        var btn = el("button", "wysiwyg-slash-item" + (idx === ws.activeIdx ? " is-active" : ""));
        btn.type = "button";
        btn.appendChild(el("span", "wysiwyg-slash-icon", "[["));
        btn.appendChild(el("span", "wysiwyg-slash-label", String(title)));
        btn.addEventListener("mousedown", function (ev) {
          ev.preventDefault();
          applyWikiTarget(String(title));
        });
        box.appendChild(btn);
      });
      var sel = window.getSelection();
      if (sel && sel.rangeCount) {
        var rect = sel.getRangeAt(0).getBoundingClientRect();
        var top = rect.bottom + 6;
        if (top + 220 > window.innerHeight) {
          top = Math.max(8, rect.top - 220);
        }
        box.style.left = Math.max(8, Math.min(window.innerWidth - 260, rect.left)) + "px";
        box.style.top = top + "px";
      }
      box.classList.remove("hidden");
    }

    function maybeTriggerWikiMenu() {
      var sel = window.getSelection();
      if (!sel || !sel.rangeCount || !sel.isCollapsed) {
        hideWikiMenu();
        return;
      }
      var r = sel.getRangeAt(0);
      var node = r.startContainer;
      if (!node || node.nodeType !== 3) {
        hideWikiMenu();
        return;
      }
      var blk = getBlockFromNode(state, node);
      if (!blk || blk.dataset.blockType === "code") {
        hideWikiMenu();
        return;
      }
      var before = (node.textContent || "").slice(0, r.startOffset);
      var triggers = [
        ["[[", "]]"],
        ["【【", "】】"],
        ["【[", "】]"],
        ["[【", "]】"],
        ["（（", "））"]
      ];
      var openAt = -1;
      var openPat = "";
      var closePat = "";
      for (var ti = 0; ti < triggers.length; ti++) {
        var idx = before.lastIndexOf(triggers[ti][0]);
        if (idx > openAt) {
          openAt = idx;
          openPat = triggers[ti][0];
          closePat = triggers[ti][1];
        }
      }
      if (openAt === -1) {
        hideWikiMenu();
        return;
      }
      var q = before.slice(openAt + openPat.length);
      if (
        q.indexOf(closePat) !== -1 ||
        q.indexOf("]]") !== -1 ||
        q.indexOf("】】") !== -1 ||
        q.indexOf("））") !== -1 ||
        q.indexOf("\n") !== -1 ||
        q.length > 64
      ) {
        hideWikiMenu();
        return;
      }
      state.wikiState = { node: node, openAt: openAt, caretAt: r.startOffset, query: q, activeIdx: 0, items: [] };
      renderWikiMenu();
    }

    updateStatusBar();
    state.canvas.addEventListener("input", function () {
      updateStatusBar();
      if (!state.isComposing) maybeTriggerWikiMenu();
    });
    state.canvas.addEventListener("kejian-image-resized", function () {
      pushUndo(state, true);
      scheduleSync(state);
    });

    /* 模式切换按钮 */
    root.addEventListener("click", function (ev) {
      var modeBtn = ev.target.closest ? ev.target.closest("[data-editor-mode]") : null;
      if (modeBtn && root.contains(modeBtn)) {
        ev.preventDefault();
        activeState = state;
        setMode(state, modeBtn.getAttribute("data-editor-mode"), true);
      }
    });

    /* 工具栏事件（兼容空工具栏） */
    if (state.toolbar) {
      state.toolbar.addEventListener("mousedown", function (ev) {
        var btn = ev.target.closest ? ev.target.closest("button[data-cmd]") : null;
        if (btn && state.toolbar.contains(btn)) {
          ev.preventDefault();
        }
      });
      state.toolbar.addEventListener("click", function (ev) {
        var btn = ev.target.closest ? ev.target.closest("button[data-cmd]") : null;
        if (!btn || !state.toolbar.contains(btn)) return;
        ev.preventDefault();
        activeState = state;
        runToolbarCommand(state, btn.getAttribute("data-cmd"));
      });
      state.toolbar.addEventListener("change", function (ev) {
        var sel = ev.target;
        if (sel && sel.matches && sel.matches("select[data-cmd='block-type']")) {
          activeState = state;
          var block = getActiveBlock(state);
          if (block) convertBlockType(state, block, sel.value);
        }
      });
    }

    /* 浮动选区气泡 */
    if (state.bubble) {
      state.bubble.addEventListener("mousedown", function (ev) {
        if (ev.target.closest && ev.target.closest("[data-bubble-cmd]")) {
          ev.preventDefault();
        }
      });
      state.bubble.addEventListener("click", function (ev) {
        var btn = ev.target.closest ? ev.target.closest("[data-bubble-cmd]") : null;
        if (!btn) return;
        ev.preventDefault();
        var cmd = btn.getAttribute("data-bubble-cmd");
        if (cmd === "to-todo") {
          var b = getActiveBlock(state);
          if (b) convertBlockType(state, b, "todo");
        } else {
          toggleInlineMark(state, cmd);
        }
      });
    }

    /* 斜杠菜单点击 */
    if (state.slash) {
      state.slash.addEventListener("mousedown", function (ev) {
        if (ev.target.closest && ev.target.closest("[data-slash-id]")) {
          ev.preventDefault();
        }
      });
      state.slash.addEventListener("click", function (ev) {
        var btn = ev.target.closest ? ev.target.closest("[data-slash-id]") : null;
        if (!btn) return;
        ev.preventDefault();
        executeSlashCommand(state, btn.getAttribute("data-slash-id"));
      });
    }

    /* 块菜单点击 */
    if (state.blockMenu) {
      state.blockMenu.addEventListener("mousedown", function (ev) {
        if (ev.target.closest && ev.target.closest("button")) {
          ev.preventDefault();
        }
      });
      state.blockMenu.addEventListener("click", function (ev) {
        var block = state.menuBlock;
        if (!block) return;
        var conv = ev.target.closest ? ev.target.closest("[data-menu-convert]") : null;
        if (conv) {
          ev.preventDefault();
          var targetType = conv.getAttribute("data-menu-convert");
          hideAllPopovers(state);
          convertBlockType(state, block, targetType);
          return;
        }
        var actBtn = ev.target.closest ? ev.target.closest("[data-menu-action]") : null;
        if (!actBtn) return;
        ev.preventDefault();
        var act = actBtn.getAttribute("data-menu-action");
        hideAllPopovers(state);
        if (act === "move-up") moveBlock(state, block, -1);
        else if (act === "move-down") moveBlock(state, block, 1);
        else if (act === "duplicate") duplicateBlock(state, block);
        else if (act === "insert-below") insertBlockAfter(state, block, { type: "p", text: "" }, true);
        else if (act === "delete") deleteBlock(state, block);
      });
    }

    /* 文件选择上传图片 */
    if (state.fileInput) {
      state.fileInput.addEventListener("change", function () {
        var file = state.fileInput.files && state.fileInput.files[0];
        var ref = state.pendingInsertAfter;
        state.pendingInsertAfter = null;
        if (file) uploadAndInsertImage(state, file, ref);
      });
    }

    /* 表单提交前强制同步 Markdown 并清除未保存脏标记 */
    if (state.form) {
      state.form.addEventListener(
        "submit",
        function () {
          if (state.root.getAttribute("data-mode") === "wysiwyg") {
            syncToTextarea(state);
          }
          state.dirty = false;
        },
        true
      );
      state.form.addEventListener("htmx:afterRequest", function (ev) {
        if (ev.detail && ev.detail.successful) {
          state.dirty = false;
        }
      });
    }
    textarea.addEventListener("input", function () {
      activeState = state;
      state.dirty = true;
    });

    /* 画布事件 */
    canvas.addEventListener("focusin", function (ev) {
      activeState = state;
      var block = getBlockFromNode(state, ev.target);
      if (block) state.lastBlock = block;
      updateToolbarState(state);
    });

    canvas.addEventListener("mouseup", function () {
      activeState = state;
      applyFormatPainterIfArmed(state);
      updateBubble(state);
    });

    canvas.addEventListener("compositionstart", function () {
      state.isComposing = true;
    });

    canvas.addEventListener("compositionend", function (ev) {
      state.isComposing = false;
      var ed = ev.target && ev.target.isContentEditable ? ev.target : null;
      if (ed) {
        var block = getBlockFromNode(state, ed);
        if (block) {
          if ((block.dataset.blockType || "p") === "todo" && block.dataset.todoShortcutRaw === "【】" && block.dataset.todoPristine === "1") {
            var ceTxt = ed.textContent || "";
            if (ceTxt === "【" || ceTxt === "【】") {
              var ceFull = ceTxt === "【】" ? "【【】】" : "【【";
              var ceRestored = convertBlockType(state, block, "p", { text: ceFull, focusEnd: false });
              if (ceRestored) {
                ceRestored.dataset.todoSuppressed = "1";
                if (ceTxt === "【】") {
                  ceRestored.dataset.todoConsumeLeftUntil = String(Date.now() + 250);
                  ceRestored.dataset.todoConsumeLeftOffset = "2";
                }
                var ceEd = ceRestored.querySelector(".wysiwyg-block-content");
                if (ceEd) {
                  setCaretOffsetIn(ceEd, 2);
                  maybeTriggerWikiMenu();
                }
              }
              return;
            }
          }
          if (checkBlockPrefixShortcut(state, block, ed)) return;
          if (checkInlineShortcut(state, ed)) {
            pushUndo(state, true);
            scheduleSync(state);
            return;
          }
          checkSlashTrigger(state, ed);
        }
      }
      pushUndo(state, false);
      scheduleSync(state);
    });

    canvas.addEventListener("input", function (ev) {
      if (state.isRestoring || state.isComposing) return;
      var target = ev.target;
      var block = getBlockFromNode(state, target);
      if (!block) return;

      if (target.classList && target.classList.contains("wysiwyg-block-content")) {
        if ((block.dataset.blockType || "p") === "p" && block.dataset.todoSuppressed === "1" && !(target.textContent || "")) {
          delete block.dataset.todoSuppressed;
        }
        if ((block.dataset.blockType || "p") === "todo" && block.dataset.todoShortcutRaw === "【】" && block.dataset.todoPristine === "1") {
          var rawTodoTxt = target.textContent || "";
          if (rawTodoTxt === "【" || rawTodoTxt === "【】") {
            var escFull = rawTodoTxt === "【】" ? "【【】】" : "【【";
            var escRestored = convertBlockType(state, block, "p", { text: escFull, focusEnd: false });
            if (escRestored) {
              escRestored.dataset.todoSuppressed = "1";
              if (rawTodoTxt === "【】") {
                escRestored.dataset.todoConsumeLeftUntil = String(Date.now() + 250);
                escRestored.dataset.todoConsumeLeftOffset = "2";
              }
              var escEd = escRestored.querySelector(".wysiwyg-block-content");
              if (escEd) {
                setCaretOffsetIn(escEd, 2);
                maybeTriggerWikiMenu();
              }
            }
            return;
          }
        }
        if ((block.dataset.blockType || "p") === "todo" && block.dataset.todoConsumeSpace === "1") {
          var tVal = (target.textContent || "").replace(/[\u00a0\u3000]/g, " ");
          block.dataset.todoConsumeSpace = "0";
          if (tVal === " ") {
            target.textContent = "";
            setCaretOffsetIn(target, 0);
            pushUndo(state, false);
            scheduleSync(state);
            return;
          }
          block.dataset.todoPristine = "0";
          delete block.dataset.todoConsumeLeftUntil;
          delete block.dataset.todoConsumeLeftOffset;
        } else if ((block.dataset.blockType || "p") === "todo") {
          if (target.textContent || "") block.dataset.todoPristine = "0";
          if (block.dataset.todoConsumeLeftUntil) {
            delete block.dataset.todoConsumeLeftUntil;
            delete block.dataset.todoConsumeLeftOffset;
          }
        }
        if (checkBlockPrefixShortcut(state, block, target)) return;
        if (checkInlineShortcut(state, target)) {
          pushUndo(state, true);
          scheduleSync(state);
          return;
        }
        checkSlashTrigger(state, target);
      }
      pushUndo(state, false);
      scheduleSync(state);
    });

    canvas.addEventListener("change", function (ev) {
      var target = ev.target;
      if (target && target.matches && target.matches("[data-d13-toggle]")) {
        handleTodoToggle(state, target);
      }
    });

    canvas.addEventListener("click", function (ev) {
      var target = ev.target;
      if (!target || !target.closest) return;

      /* 点击空白处聚焦最后一段 */
      if (target === canvas) {
        var blocks = getBlocks(state);
        var last = blocks[blocks.length - 1];
        if (!last || last.dataset.blockType === "divider" || last.dataset.blockType === "image") {
          insertBlockAfter(state, last, { type: "p", text: "" }, true);
        } else {
          var ed = getPrimaryEditable(last);
          if (ed) focusEditable(ed, true);
        }
        return;
      }

      var handle = target.closest(".wysiwyg-handle");
      if (handle) {
        ev.preventDefault();
        var hBlock = getBlockFromNode(state, handle);
        if (hBlock) openBlockMenu(state, hBlock, handle);
        return;
      }

      var timerBtn = target.closest("[data-action='d13-timer']");
      if (timerBtn) {
        ev.preventDefault();
        handleStartTimer(state, timerBtn);
        return;
      }

      var copyBtn = target.closest("[data-action='copy-code']");
      if (copyBtn) {
        ev.preventDefault();
        var cBlock = getBlockFromNode(state, copyBtn);
        var cEd = cBlock ? cBlock.querySelector(".wysiwyg-block-content") : null;
        copyPlainText(cEd ? cEd.textContent || "" : "");
        return;
      }

      var calloutBtn = target.closest("[data-action='cycle-callout']");
      if (calloutBtn) {
        ev.preventDefault();
        var cb = getBlockFromNode(state, calloutBtn);
        if (cb) {
          var cur = cb.dataset.calloutType || "NOTE";
          var idx = (CALLOUT_TYPES.indexOf(cur) + 1) % CALLOUT_TYPES.length;
          var nextType = CALLOUT_TYPES[idx];
          cb.dataset.calloutType = nextType;
          calloutBtn.textContent = CALLOUT_LABELS[nextType] || nextType;
          pushUndo(state, true);
          scheduleSync(state);
        }
        return;
      }

      var tBtn = target.closest("[data-table-cmd]");
      if (tBtn) {
        ev.preventDefault();
        var tb = getBlockFromNode(state, tBtn);
        if (tb) handleTableCommand(state, tb, tBtn.getAttribute("data-table-cmd"));
        return;
      }

      var wiki = target.closest("a.wiki-link");
      if (wiki && (ev.ctrlKey || ev.metaKey)) {
        return;
      } else if (wiki) {
        ev.preventDefault();
      }
    });

    /* 键盘快捷键与导航 */
    root.addEventListener("keydown", function (ev) {
      if (state.root.getAttribute("data-mode") !== "wysiwyg") return;
      var mod = ev.ctrlKey || ev.metaKey;
      var key = (ev.key || "").toLowerCase();

      if (key === "escape") {
        if (
          (state.slash && !state.slash.classList.contains("hidden")) ||
          (state.blockMenu && !state.blockMenu.classList.contains("hidden")) ||
          (state.bubble && !state.bubble.classList.contains("hidden")) ||
          state.formatPainter
        ) {
          ev.preventDefault();
          hideAllPopovers(state);
          if (state.formatPainter) {
            state.formatPainter = null;
            state.canvas.classList.remove("format-painter-active");
            updateToolbarState(state);
          }
        }
        return;
      }

      if (mod && !ev.altKey) {
        if (key === "s" && ev.shiftKey) {
          ev.preventDefault();
          toggleInlineMark(state, "strike");
          return;
        }
        if (key === "s" && !ev.shiftKey) {
          ev.preventDefault();
          submitSaveForm(state);
          return;
        }
        if (key === "b") {
          ev.preventDefault();
          toggleInlineMark(state, "bold");
          return;
        }
        if (key === "i") {
          ev.preventDefault();
          toggleInlineMark(state, "italic");
          return;
        }
        if (key === "u") {
          ev.preventDefault();
          toggleInlineMark(state, "underline");
          return;
        }
        if (key === "e") {
          ev.preventDefault();
          toggleInlineMark(state, "code");
          return;
        }
        if (key === "z" && ev.shiftKey) {
          ev.preventDefault();
          doRedo(state);
          return;
        }
        if (key === "z" && !ev.shiftKey) {
          ev.preventDefault();
          doUndo(state);
          return;
        }
        if (key === "y" && !ev.shiftKey) {
          ev.preventDefault();
          doRedo(state);
          return;
        }
        if (key === "1" || key === "2" || key === "3" || key === "0") {
          var targetBlk = getBlockFromNode(state, getActiveEditable(state));
          if (targetBlk) {
            ev.preventDefault();
            var nextTy = key === "0" ? "p" : "h" + key;
            convertBlockType(state, targetBlk, nextTy);
            return;
          }
        }
      }

      if (state.isComposing) return;

      /* 双链 [[ 补全菜单键盘导航 */
      if (state.wikiState && state.wikilink && !state.wikilink.classList.contains("hidden")) {
        if (ev.key === "ArrowDown") {
          ev.preventDefault();
          state.wikiState.activeIdx += 1;
          renderWikiMenu();
          return;
        }
        if (ev.key === "ArrowUp") {
          ev.preventDefault();
          state.wikiState.activeIdx -= 1;
          renderWikiMenu();
          return;
        }
        if (ev.key === "Enter") {
          ev.preventDefault();
          var pickWl = state.wikiState.items && state.wikiState.items[state.wikiState.activeIdx];
          if (pickWl) applyWikiTarget(String(pickWl));
          return;
        }
        if (ev.key === "Escape") {
          ev.preventDefault();
          hideWikiMenu();
          return;
        }
      }

      /* 斜杠菜单键盘导航 */
      if (state.slashState && state.slash && !state.slash.classList.contains("hidden")) {
        if (ev.key === "ArrowDown") {
          ev.preventDefault();
          state.slashState.activeIdx += 1;
          renderSlashMenu(state);
          return;
        }
        if (ev.key === "ArrowUp") {
          ev.preventDefault();
          state.slashState.activeIdx -= 1;
          renderSlashMenu(state);
          return;
        }
        if (ev.key === "Enter") {
          ev.preventDefault();
          var picked = state.slashState.items[state.slashState.activeIdx];
          if (picked) executeSlashCommand(state, picked.id);
          return;
        }
      }

      if (ev.target && ev.target.tagName && ev.target.tagName.toUpperCase() === "INPUT") return;
      var ed = getActiveEditable(state);
      if (!ed) return;
      var block = getBlockFromNode(state, ed);
      if (!block) return;

      if (ev.key === "Tab") {
        ev.preventDefault();
        if (block.dataset.blockType === "table") {
          var cell = ed.closest("th, td");
          if (cell) stepTableCell(state, cell, ev.shiftKey);
        } else if (block.dataset.blockType === "code") {
          var selT = window.getSelection();
          if (selT && selT.rangeCount) {
            var rT = selT.getRangeAt(0);
            rT.deleteContents();
            var sp = document.createTextNode("  ");
            rT.insertNode(sp);
            rT.setStartAfter(sp);
            rT.collapse(true);
            selT.removeAllRanges();
            selT.addRange(rT);
            pushUndo(state, false);
            scheduleSync(state);
          }
        } else {
          indentBlock(state, block, ev.shiftKey ? -1 : 1);
        }
        return;
      }

      if (ev.key === "Enter") {
        handleEnterKey(state, block, ed, ev);
        return;
      }

      if (ev.key === "Backspace") {
        handleBackspaceKey(state, block, ed, ev);
        return;
      }

      if (ev.key === "Delete") {
        if (tryRestoreTodoBrackets(state, block, ed, ev, true)) return;
        return;
      }

      if (ev.key === "ArrowLeft") {
        if (block.dataset.todoConsumeLeftUntil) {
          var leftUntil = Number(block.dataset.todoConsumeLeftUntil) || 0;
          var expectedOff = Number(block.dataset.todoConsumeLeftOffset || "0");
          delete block.dataset.todoConsumeLeftUntil;
          delete block.dataset.todoConsumeLeftOffset;
          var lSel = window.getSelection();
          if (Date.now() <= leftUntil && lSel && lSel.rangeCount && lSel.isCollapsed && getCaretOffsetIn(ed) === expectedOff) {
            ev.preventDefault();
            return;
          }
        }
        return;
      }

      if (ev.key === "ArrowUp") {
        handleArrowNavigation(state, block, ed, -1, ev);
        return;
      }

      if (ev.key === "ArrowDown") {
        handleArrowNavigation(state, block, ed, 1, ev);
      }
    });

    /* 粘贴图片上传 + 纯文本安全粘贴 */
    canvas.addEventListener("paste", function (ev) {
      var cd = ev.clipboardData;
      if (!cd) return;
      if (cd.items) {
        for (var i = 0; i < cd.items.length; i++) {
          var item = cd.items[i];
          if (item.kind === "file" && item.type && item.type.indexOf("image/") === 0) {
            var file = item.getAsFile();
            if (file) {
              ev.preventDefault();
              uploadAndInsertImage(state, file, getActiveBlock(state));
              return;
            }
          }
        }
      }

      if (ev.target && ev.target.tagName && ev.target.tagName.toUpperCase() === "INPUT") return;
      var ed = getActiveEditable(state);
      if (!ed) return;
      var block = getBlockFromNode(state, ed);
      if (!block) return;
      var plain = cd.getData("text/plain");
      if (typeof plain !== "string") return;

      ev.preventDefault();
      if (block.dataset.blockType !== "code" && block.dataset.blockType !== "table" && plain.indexOf("\n") !== -1) {
        var parsed = parseMarkdownToBlocks(plain);
        if (parsed.length > 1) {
          pushUndo(state, true);
          state.suppressUndo = true;
          try {
            var ref = block;
            for (var j = 0; j < parsed.length; j++) {
              if (j === 0 && !(ed.textContent || "").trim() && (block.dataset.blockType || "p") === "p") {
                ref = convertBlockType(state, block, parsed[j].type, parsed[j]);
              } else {
                ref = insertBlockAfter(state, ref, parsed[j], j === parsed.length - 1);
              }
            }
          } finally {
            state.suppressUndo = false;
          }
          pushUndo(state, true);
          scheduleSync(state);
          return;
        }
      }

      var sel = window.getSelection();
      if (sel && sel.rangeCount) {
        var r = sel.getRangeAt(0);
        r.deleteContents();
        var tn = document.createTextNode(plain.replace(/\r\n/g, "\n"));
        r.insertNode(tn);
        r.setStartAfter(tn);
        r.collapse(true);
        sel.removeAllRanges();
        sel.addRange(r);
        pushUndo(state, true);
        scheduleSync(state);
      }
    });

    /* HTML5 拖拽重排 */
    canvas.addEventListener("dragstart", function (ev) {
      var handle = ev.target.closest ? ev.target.closest(".wysiwyg-handle") : null;
      if (!handle) return;
      var block = getBlockFromNode(state, handle);
      if (!block) return;
      state.dragBlock = block;
      block.classList.add("is-dragging");
      if (ev.dataTransfer) {
        ev.dataTransfer.effectAllowed = "move";
        try {
          ev.dataTransfer.setData("text/plain", "kejian-block");
        } catch (_err) {
          /* ignore */
        }
      }
    });

    canvas.addEventListener("dragover", function (ev) {
      if (!state.dragBlock) return;
      ev.preventDefault();
      var target = getBlockFromNode(state, ev.target);
      if (!target || target === state.dragBlock) return;
      var rect = target.getBoundingClientRect();
      var before = ev.clientY < rect.top + rect.height / 2;
      clearDragClasses(state);
      state.dragBlock.classList.add("is-dragging");
      target.classList.add(before ? "drop-before" : "drop-after");
      state.dropPos = { target: target, before: before };
    });

    canvas.addEventListener("drop", function (ev) {
      if (!state.dragBlock) return;
      ev.preventDefault();
      var drag = state.dragBlock;
      var pos = state.dropPos;
      state.dragBlock = null;
      state.dropPos = null;
      clearDragClasses(state);
      if (!pos || !pos.target || pos.target === drag) return;
      if (pos.before) {
        state.canvas.insertBefore(drag, pos.target);
      } else {
        state.canvas.insertBefore(drag, pos.target.nextSibling);
      }
      renumberOrderedLists(state);
      pushUndo(state, true);
      scheduleSync(state);
    });

    canvas.addEventListener("dragend", function () {
      state.dragBlock = null;
      state.dropPos = null;
      clearDragClasses(state);
    });
  }

  var navGuardsBound = false;

  function hasDirtyEditor() {
    return Boolean(activeState && activeState.dirty && document.body.contains(activeState.root));
  }

  function bindGlobalNavAndOutlineGuards() {
    if (navGuardsBound) return;
    navGuardsBound = true;

    window.addEventListener("beforeunload", function (ev) {
      if (!hasDirtyEditor()) return;
      ev.preventDefault();
      ev.returnValue = "";
    });

    document.addEventListener("click", function (ev) {
      var target = ev.target;
      if (!target || !target.closest) return;

      var outlineLink = target.closest("a.outline-jump[data-outline-idx]");
      if (outlineLink) {
        ev.preventDefault();
        var idx = parseInt(outlineLink.getAttribute("data-outline-idx") || "-1", 10);
        if (idx < 0) return;
        var root = document.getElementById("kejian-wysiwyg-root");
        var mode = root ? root.getAttribute("data-mode") : "source";
        var candidates = [];
        if (mode === "wysiwyg" && root) {
          var wysiwygCanvas = root.querySelector("#kejian-wysiwyg-canvas");
          if (wysiwygCanvas) {
            candidates = wysiwygCanvas.querySelectorAll('.wysiwyg-block[data-block-type^="h"]');
          }
        }
        if (!candidates.length) {
          var preview = document.querySelector(".note-preview, #note-preview, article");
          if (preview) {
            candidates = preview.querySelectorAll("h1, h2, h3, h4, h5, h6");
          }
        }
        var headingEl = candidates[idx];
        if (headingEl && headingEl.scrollIntoView) {
          headingEl.scrollIntoView({ behavior: "smooth", block: "center" });
        }
        return;
      }

      if (!hasDirtyEditor()) return;
      var link = target.closest("a[href]");
      if (!link) return;
      if (activeState && activeState.root.contains(link)) return;
      var href = link.getAttribute("href") || "";
      if (!href || href.charAt(0) === "#") return;
      if (!window.confirm("当前笔记有未保存修改，确定离开吗？")) {
        ev.preventDefault();
        ev.stopPropagation();
      }
    });

    document.addEventListener("htmx:beforeRequest", function (ev) {
      if (!hasDirtyEditor()) return;
      var elt = ev.detail && ev.detail.elt;
      if (activeState && elt && (elt === activeState.form || activeState.root.contains(elt))) {
        return;
      }
      if (!window.confirm("当前笔记有未保存修改，确定离开吗？")) {
        ev.preventDefault();
      }
    });
  }

  function boot() {
    bindGlobalNavAndOutlineGuards();
    var root = document.getElementById("kejian-wysiwyg-root");
    if (root) initRoot(root);
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot);
  } else {
    boot();
  }
  document.addEventListener("htmx:afterSwap", boot);
})();
