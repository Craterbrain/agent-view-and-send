// Claude Code's prompts on this PC (permission prompts, questions), answered here. The server keeps them while Claude
// Code's hook waits (avs hook claude); /api/state lists them and this draws one card each above the tab bar, on every tab.
window.AVSClaude = (() => {
  const $ = id => document.getElementById(id);
  const esc = s => String(s ?? "").replace(/[&<>"]/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
  let shown = "";                                   // ids on screen: redraw only when they change, so choices in progress stay
  const picks = {};                                 // prompt id -> question -> Set of chosen labels

  function card(p) {
    const where = p.where ? `<small class="ccw">${esc(p.where)}</small>` : "";
    if (p.kind === "permission") {
      return `<div class="card" data-cc="${p.id}"><h4>Claude Code: ${esc(p.title)}</h4>${where}${p.detail ? `<code>${esc(p.detail)}</code>` : ""}` +
        `<div class="btns"><button data-ccpc="${p.id}">Answer on PC</button><button data-ccd="${p.id}">Deny</button><button class="pri" data-cca="${p.id}">Allow</button></div></div>`;
    }
    picks[p.id] = picks[p.id] || {};
    const qs = p.questions.map((q, i) => `<h4>${esc(q.header || "Question")}</h4>${esc(q.question)}${q.multiSelect ? " <small>(choose any)</small>" : ""}` +
      q.options.map(o => `<button class="opt" data-ccq="${p.id}" data-qi="${i}" data-v="${esc(o.label)}">${esc(o.label)}<small>${esc(o.description)}</small></button>`).join("") +
      `<input data-cct="${p.id}" data-qi="${i}" placeholder="Or type an answer">`).join("");
    return `<div class="card" data-cc="${p.id}"><h4>Claude Code asks</h4>${where}${qs}` +
      `<div class="btns"><button data-ccpc="${p.id}">Answer on PC</button><button class="pri" data-ccs="${p.id}">Send</button></div></div>`;
  }

  let list = [];
  function draw(items) {
    list = items || [];
    const ids = list.map(p => p.id).join();
    if (ids === shown) return;
    shown = ids;
    $("ccq").innerHTML = list.map(card).join("");
  }

  async function send(id, body) {
    const el = document.querySelector(`[data-cc="${id}"]`);
    if (el) el.querySelectorAll("button").forEach(b => b.disabled = true);
    try {
      const r = await fetch(`/api/claude/answer/${id}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
      if (!r.ok && el) el.insertAdjacentHTML("beforeend", `<small class="ccw">${esc(await r.text())}</small>`);
    } catch (e) { if (el) el.querySelectorAll("button").forEach(b => b.disabled = false); return; }
    if (el) el.remove();
    shown = shown.split(",").filter(x => x !== id).join();
    delete picks[id];
  }

  document.addEventListener("click", e => {
    const b = e.target.closest("#ccq button");
    if (!b) return;
    const d = b.dataset;
    if (d.cca) send(d.cca, { allow: true });
    else if (d.ccd) send(d.ccd, { allow: false });
    else if (d.ccpc) send(d.ccpc, { pc: true });
    else if (d.ccq) {
      const p = list.find(x => x.id === d.ccq), q = p && p.questions[+d.qi];
      if (!q) return;
      const set = picks[d.ccq][q.question] = picks[d.ccq][q.question] || new Set();
      if (q.multiSelect) set.has(d.v) ? set.delete(d.v) : set.add(d.v); else { set.clear(); set.add(d.v); }
      b.parentElement.querySelectorAll(`button.opt[data-ccq="${d.ccq}"][data-qi="${d.qi}"]`).forEach(o => o.classList.toggle("on", set.has(o.dataset.v)));
    } else if (d.ccs) {
      const p = list.find(x => x.id === d.ccs);
      if (!p) return;
      const answers = {};
      p.questions.forEach((q, i) => {
        const typed = document.querySelector(`input[data-cct="${p.id}"][data-qi="${i}"]`).value.trim();
        const chosen = [...(picks[p.id][q.question] || [])];
        const a = typed || chosen.join(", ");
        if (a) answers[q.question] = a;
      });
      if (Object.keys(answers).length) send(p.id, { answers });
    }
  });

  return { draw };
})();
