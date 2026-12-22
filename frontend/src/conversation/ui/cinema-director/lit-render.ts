/** Shared declarative `lit-html` rendering boundary for Cinema Director, Video Theater & Slide Studio. */
import "./lit-document-shim";
import { html, nothing, type TemplateResult } from "lit-html";
import { keyed } from "lit-html/directives/keyed.js";
import { live } from "lit-html/directives/live.js";
import { repeat } from "lit-html/directives/repeat.js";
import { safeLitRender } from "../../../ui/lit";

export { html, keyed, live, nothing, repeat, safeLitRender, type TemplateResult };
