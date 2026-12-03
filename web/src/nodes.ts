import type { TemplateResult } from "lit";
import { html, nothing } from "lit";
import type { ClusterNode, ClusterView } from "./api";
import { api } from "./api";
import { Page } from "./page";
import { menuButton, taskLine } from "./shared";

const STATE_LABEL: Record<ClusterNode["state"], string> = {
  leader: "leader",
  online: "online",
  offline: "offline",
  needs_upgrade: "needs upgrade",
};

const STATE_CHIP: Record<ClusterNode["state"], string> = {
  leader: "chip-ok",
  online: "chip-ok",
  offline: "chip-bad",
  needs_upgrade: "chip-warn",
};

// The machines of the cluster, as this machine's service sees them
export class OrchNodes extends Page {
  static override properties = {
    ...Page.properties,
    cluster: { state: true },
  };

  declare cluster: ClusterView;

  constructor() {
    super();
    this.cluster = { enabled: false, majority: null, nodes: [] };
  }

  protected async load(): Promise<void> {
    this.cluster = await api.nodes();
  }

  private renderNode(n: ClusterNode): TemplateResult {
    const upgrade = n.needs_upgrade ? `needs orch ${n.needs_upgrade}` : "";
    return html`
      <section class="block node">
        <header class="block-head">
          <span class="dot dot-${n.state === "offline" ? "blocked" : "in_progress"}"></span>
          <h2>${n.name}</h2>
          ${n.me ? html`<span class="chip">this machine</span>` : nothing}
          <span class="chip ${STATE_CHIP[n.state]}">${STATE_LABEL[n.state]}</span>
          ${n.role ? html`<span class="chip">${n.role}</span>` : nothing}
          <span class="topbar-spacer"></span>
          <span class="mono muted">${n.version ?? "–"}</span>
        </header>
        <p class="block-note muted">
          ${n.addr ? html`<span class="mono">${n.addr}</span>` : nothing}
          ${upgrade ? html` · ${upgrade}` : nothing}
          ${n.upgrade_error ? html` · upgrade failed: ${n.upgrade_error}` : nothing}
          ${n.problem ? html` · ${n.problem}` : nothing}
        </p>
        <div class="node-projects">
          ${
            n.projects.length > 0
              ? n.projects.map((p) => html`<span class="chip">${p}</span>`)
              : html`<span class="muted">No projects</span>`
          }
        </div>
        ${
          n.running.length > 0
            ? n.running.map((c) => taskLine(c, { repo: true }))
            : html`<p class="block-empty">Nothing running</p>`
        }
      </section>
    `;
  }

  // A leader that cannot commit changes no task, so the page says it first
  private renderMajority(): TemplateResult | typeof nothing {
    const m = this.cluster.majority;
    if (m === null || m.holds) {
      return nothing;
    }

    return html`<div class="error-bar">This machine leads without a majority: ${m.ready} of ${m.voters} voters answer, ${m.needed} needed. No task changes state until the others take entries.</div>`;
  }

  override render(): TemplateResult {
    const running = this.cluster.nodes.reduce((sum, n) => sum + n.running.length, 0);
    return html`
      <header class="pane-head">${menuButton()}<span class="nav-glyph">◇</span><h1>Nodes</h1>
        ${
          this.cluster.enabled
            ? html`<span class="muted">${this.cluster.nodes.length} nodes, ${running} running</span>`
            : nothing
        }
      </header>
      <div class="page">
        ${this.error ? html`<div class="error-bar">${this.error}</div>` : nothing}
        ${this.renderMajority()}
        ${
          !this.loaded
            ? html`<p class="block-empty">Loading…</p>`
            : this.cluster.enabled
              ? this.cluster.nodes.map((n) => this.renderNode(n))
              : html`<div class="inbox-zero"><span class="inbox-zero-mark">◇</span>
                  <p>The cluster is off. orch runs on this machine only, since the config has no <code>cluster</code> section.</p></div>`
        }
      </div>
    `;
  }
}

customElements.define("orch-nodes", OrchNodes);
