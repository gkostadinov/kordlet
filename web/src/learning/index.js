// Learning (BUILD_PLAN P10-04): what the self-improvement loop did, in four lists — learned (held past the canary
// window), trying (still inside it), every change, and what was reverted — each change with an undo while it is
// the scope's current state (`/api/v2/learning/*`). Above them, per scope, what the eval role observes (P7-08): its
// cases, the volume the gate needs, the time to a first decision, and why it only observes. At the top, the owner sets
// each scope's learning mode (`/api/v2/learning/mode`), with what custody allows and the power test the eval role
// reported, and a refusal said under the switch.

import { el, region, toast } from "../shell/index.js";

export const LISTS = /** @type {const} */ ([
  ["learned", "Learned"],
  ["trying", "Trying"],
  ["changed", "Every change"],
  ["reverted", "Reverted"],
]);

/** The words of the eval directory's isolation. @param {string | null | undefined} level */
export function isolationText(level) {
  return (
    {
      os_user: "Hidden material is kept from every session by its own OS user.",
      sandbox_only: "Hidden material is kept from sandboxed sessions only; a bypass session could read it.",
    }[level ?? ""] ?? "Isolation not recorded."
  );
}

/** A scope's power curve in words: how likely the gate is to see a real improvement with that many cases. @param {[number, number][]} curve */
export function powerText(curve) {
  if (!curve?.length) return "No power test yet.";
  return curve.map(([n, p]) => `${n} cases: ${Math.round(p * 100)}%`).join(" · ");
}

/** The words of why a scope moved. @param {string} reason */
export function reasonText(reason) {
  return { promoted: "Promoted by the gate", rolled_back: "Rolled back by a monitor", owner: "Changed by you" }[reason] ?? reason;
}

/** How many of something, with the plural only when it is not one. @param {number} n @param {string} one */
const count = (n, one) => `${n} ${n === 1 ? one : `${one}s`}`;

/** A wait in days, in rough words: "about 3 weeks". @param {number} days */
export function durationText(days) {
  if (days < 1.5) return "about a day";
  if (days < 14) return `about ${Math.round(days)} days`;
  if (days < 60) return `about ${Math.round(days / 7)} weeks`;
  return `about ${Math.round(days / 30)} months`;
}

/** When the gate could make its first decision, in words. @param {any} o what the eval role observed */
export function decisionText(o) {
  const d = o?.est_days_to_decision;
  if (d === 0) return "enough cases for a first decision now";
  if (typeof d === "number" && Number.isFinite(d) && d > 0) return `${durationText(d)} to the first decision`;
  return "not enough cases yet for a first decision at this pace";
}

/** The cases of a scope in one line: how many, how they are split, and when a first decision could come. @param {any} o */
export function casesText(o) {
  const n = Number(o?.cases ?? 0);
  if (!n) return `No cases yet · ${decisionText(o)}`;
  const split = `${o.dev ?? 0} to learn from, ${o.gate ?? 0} held back for checking, ${o.sealed ?? 0} sealed`;
  return `${count(n, "case")} (${split}) · ${decisionText(o)}`;
}

/** What state the cases are in, and how many came from v1. @param {any} o */
export function stateText(o) {
  return [
    o?.admitted ? `${o.admitted} ready to replay` : "",
    o?.pending ? `${o.pending} waiting for a check` : "",
    o?.regression_only ? `${o.regression_only} for regression checks only` : "",
    o?.refused ? `${o.refused} not usable` : "",
    o?.v1_builtin ? `${o.v1_builtin} from v1 history (a baseline only)` : "",
  ]
    .filter(Boolean)
    .join(" · ");
}

/** The volume the power test reads, against what the gate needs. @param {any} o */
export function volumeText(o) {
  const rate = Number(o?.replay_per_window ?? 0);
  const per = rate > 0 && rate < 1 ? "Less than 1 replay case" : count(Math.round(rate), "replay case");
  return `${per} every 4 weeks; the gate needs ${o?.min_cases ?? "?"}.`;
}

/** Why a mode the owner asked for is not running, from the role's note ("shadow: refused, ..."). @param {string | null | undefined} requested */
export function refusalText(requested) {
  if (!requested) return "";
  const [mode, ...rest] = String(requested).split(":");
  const why = rest.join(":").trim();
  if (/custody isolation/.test(why)) {
    return `You asked for ${mode}. It is refused: the cases held back for checking are not kept apart from sessions on this machine.`;
  }
  if (/not served/.test(why)) return `You asked for ${mode}. This release does not run it yet.`;
  return `You asked for ${mode}. It is not running: ${why || "no reason recorded"}.`;
}

/** What the scope runs in, in words. @param {any} o */
export function modeText(o) {
  if (o?.mode === "off") return "Off for this scope.";
  if (o?.mode === "observe") return "Only observing: Kordlet collects cases and changes nothing.";
  return o?.mode ? `Running in ${o.mode}.` : "";
}

/**
 * The page-wide notice when learning can only observe: this host does not keep the checking cases apart from
 * sessions, so shadow and auto are refused everywhere.
 * @param {any} answer the scopes answer
 */
export function custodyNotice(answer) {
  if (!answer?.custody || answer.custody === "isolated") return "";
  return (
    "Learning only observes here. The cases held back for checking are not kept apart from sessions on this machine " +
    "(no custody isolation), so shadow and auto are refused."
  );
}

/**
 * What a scope's open canary runs without, in words: a monitor whose baseline had nothing to compare with is off,
 * and the page says so instead of leaving it silent.
 * @param {string[] | null | undefined} off the scope's disarmed monitors
 */
export function disarmedText(off) {
  if (!off?.length) return "";
  if (off.includes("time_to_done")) {
    return "The canary does not watch how long cards take: the cards it compares with recorded no finish times.";
  }
  return `The canary runs without these checks: ${off.join(", ")}.`;
}

/** The learning modes the owner may pick, least to most. */
export const MODES = /** @type {const} */ (["off", "observe", "shadow", "auto"]);

/** A scope's mode, and the mode it runs in when that differs. @param {any} r a row of `/api/v2/learning/modes` */
export function effectiveText(r) {
  const mode = String(r?.mode ?? "observe");
  const effective = String(r?.effective ?? mode);
  return effective === mode ? mode : `${mode} (runs as ${effective})`;
}

/** What custody allows, above the mode switch. @param {string | null | undefined} custody */
export function custodyModeText(custody) {
  if (custody === "isolated") return "Custody is isolated on this machine: every mode may be set.";
  if (!custody) return "Custody has not been checked on this machine yet: only off and observe may be set.";
  return "The cases held back for checking are not kept apart from sessions on this machine: only off and observe may be set.";
}

/**
 * A scope's reported power test, against what auto needs.
 * @param {any} power the scope's evidence from `/api/v2/learning/modes`
 * @param {number} target the power auto needs
 */
export function powerReportText(power, target) {
  if (!power) return "No power test reported yet: auto waits for one.";
  const at = Math.round(Number(power.at_volume ?? 0) * 100);
  const need = Math.round(Number(target ?? 0.8) * 100);
  const volume = Math.round(Number(power.volume ?? 0));
  const verdict = power.passes ? "enough for auto" : `auto needs ${need}%`;
  return `At ${volume} replay cases every 4 weeks the gate would see a real improvement ${at}% of the time (${verdict}).`;
}

/** Every line said under a scope about what the eval role observed. @param {any} o */
export function observedLines(o) {
  if (!o) return ["Nothing observed yet."];
  return [
    casesText(o),
    stateText(o),
    o.cases ? volumeText(o) : "",
    modeText(o),
    refusalText(o.requested),
    o.weaknesses ? `${count(o.weaknesses, "weak spot")} found in the cases to learn from.` : "",
    o.skipped_model_steps ? `${count(o.skipped_model_steps, "step")} skipped: no model is set up for learning.` : "",
  ].filter(Boolean);
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "learning");
  if (!host) return;
  const tabs = el("div", { class: "tabs", role: "tablist" });
  const body = el("ul", { class: "changes", "aria-label": "Changes" });
  const scopes = el("section", { class: "learning-scopes", "aria-label": "What the gate can see" });
  const modes = el("section", { class: "learning-modes", "aria-label": "Learning mode per scope" });
  host.append(el("h2", { text: "Learning" }), modes, scopes, tabs, body);

  /**
   * One mode switch: a scope (fixed, or typed for a new one), the four modes, and the refusal said under it.
   * @param {string} scope @param {string} mode
   */
  function modeSwitch(scope, mode) {
    const scopeInput = scope
      ? null
      : /** @type {HTMLInputElement} */ (el("input", { type: "text", placeholder: "project:<id>", "aria-label": "Scope" }));
    const select = /** @type {HTMLSelectElement} */ (el("select", { "aria-label": "Learning mode" }, MODES.map((m) => el("option", { value: m, text: m }))));
    select.value = mode || "observe";
    const said = el("p", { class: "error", role: "alert" });
    const set = el("button", { type: "button", text: "Set" });
    set.addEventListener("click", async () => {
      const target = scope || scopeInput?.value.trim() || "";
      set.setAttribute("disabled", "");
      said.textContent = "";
      try {
        await app.api.call("POST", "/api/v2/learning/mode", { body: { scope: target, mode: select.value } });
        toast(app, `${target} is in ${select.value}`);
        void refreshModes();
        void refreshScopes();
      } catch (e) {
        said.textContent = e instanceof Error ? e.message : String(e);
      } finally {
        set.removeAttribute("disabled");
      }
    });
    return el("div", { class: "mode-switch" }, [...(scopeInput ? [scopeInput] : []), select, set, said]);
  }

  async function refreshModes() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/learning/modes"));
      const rows = answer?.scopes ?? [];
      modes.replaceChildren(
        el("h3", { text: "Learning mode" }),
        el("p", { class: "muted", text: custodyModeText(answer?.custody) }),
        el(
          "ul",
          { class: "scope-modes" },
          rows.map((/** @type {any} */ r) =>
            el("li", { "data-scope": String(r.scope) }, [
              el("strong", { text: String(r.scope) }),
              el("span", { text: ` ${effectiveText(r)}` }),
              ...(r.why ? [el("p", { class: "learning-notice", role: "note", text: String(r.why) })] : []),
              el("p", { class: "muted", text: powerReportText(r.power, answer?.power_target) }),
              modeSwitch(String(r.scope), String(r.mode)),
            ]),
          ),
        ),
        el("p", { class: "muted", text: "Another scope:" }),
        modeSwitch("", "observe"),
      );
    } catch (e) {
      modes.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }

  async function refreshScopes() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/learning/scopes"));
      if (!answer?.available) {
        scopes.replaceChildren(el("p", { class: "muted", text: String(answer?.reason ?? "The eval plane is not available here.") }));
        return;
      }
      const rows = answer.scopes ?? [];
      const notice = custodyNotice(answer);
      scopes.replaceChildren(
        ...(notice ? [el("p", { class: "learning-notice", role: "note", text: notice })] : []),
        el("p", { class: "isolation", text: isolationText(answer.isolation) }),
        rows.length
          ? el(
              "ul",
              { class: "scope-power" },
              rows.map((/** @type {any} */ r) =>
                el("li", { "data-scope": String(r.scope) }, [
                  el("strong", { text: String(r.scope) }),
                  el("span", { text: ` ${r.proposed} proposed, ${r.decided} decided, ${r.passed} passed` }),
                  el("p", { class: "muted", text: `Power: ${powerText(r.power_curve)}` }),
                  el(
                    "ul",
                    { class: "scope-observed", "aria-label": "What learning sees in this scope" },
                    [...observedLines(r.observed), disarmedText(answer.disarmed?.[r.scope])]
                      .filter(Boolean)
                      .map((line) => el("li", { text: line })),
                  ),
                ]),
              ),
            )
          : el("p", { class: "muted", text: "No proposals yet." }),
      );
    } catch (e) {
      scopes.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  let current = "learned";

  for (const [name, label] of LISTS) {
    const b = el("button", { type: "button", role: "tab", "data-tab": name, "aria-selected": String(name === current), text: label });
    b.addEventListener("click", () => {
      current = name;
      for (const t of tabs.querySelectorAll("[data-tab]")) t.setAttribute("aria-selected", String(t.getAttribute("data-tab") === name));
      void refresh();
    });
    tabs.append(b);
  }

  /** @param {any} c */
  function row(c) {
    const kids = [
      el("strong", { text: c.scope }),
      el("span", { text: ` ${c.previous ?? "default"} → ${c.variant ?? "default"}` }),
      el("p", { class: "muted", text: `${reasonText(c.reason)} · ${new Date(c.at).toLocaleString()}` }),
    ];
    if (c.current) {
      const undo = el("button", { type: "button", text: "Undo" });
      undo.addEventListener("click", async () => {
        undo.setAttribute("disabled", "");
        try {
          await app.api.call("POST", `/api/v2/learning/${encodeURIComponent(c.id)}/undo`, { body: {} });
          toast(app, `${c.scope} is back to ${c.previous ?? "default"}`);
          void refresh();
        } catch (e) {
          undo.removeAttribute("disabled");
          toast(app, e instanceof Error ? e.message : String(e), "error");
        }
      });
      kids.push(undo);
    }
    return el("li", { class: "change", "data-change": c.id }, kids);
  }

  async function refresh() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", `/api/v2/learning/${current}`));
      const items = answer?.items ?? [];
      body.replaceChildren(...(items.length ? items.map(row) : [el("li", { class: "muted", text: "Nothing here yet." })]));
    } catch (e) {
      body.replaceChildren(el("li", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "learning") {
      void refresh();
      void refreshModes();
      void refreshScopes();
    }
  });
}
