/// Names, links and logos for the user-facing pages. Product, app and agent
/// names are proper nouns and stay untranslated.

import meshyLogo from '../../assets/product/brand/meshy-logo-green.svg';
import meshyIcon from '../../assets/product/brand/meshy-icon-render-64.svg';
import claudeCode from '../../assets/product/agents/claudecode-color.svg';
import codex from '../../assets/product/agents/codex-color.svg';
import cursor from '../../assets/product/agents/cursor.svg';
import geminiCli from '../../assets/product/agents/geminicli-color.svg';
import copilot from '../../assets/product/agents/githubcopilot.svg';
import opencode from '../../assets/product/agents/opencode.svg';
import windsurf from '../../assets/product/agents/windsurf.svg';
import kiro from '../../assets/product/agents/kiro-color.svg';
import trae from '../../assets/product/agents/trae-color.svg';
import qwen from '../../assets/product/agents/qwen-color.svg';
import codebuddy from '../../assets/product/agents/codebuddy-color.svg';
import openclaw from '../../assets/product/agents/openclaw-color.svg';
import hermes from '../../assets/product/agents/hermesagent.svg';
import cline from '../../assets/product/agents/cline.svg';
import goose from '../../assets/product/agents/goose.svg';
import antigravity from '../../assets/product/agents/antigravity-color.svg';
import pi from '../../assets/product/agents/pi.svg';
import amp from '../../assets/product/agents/amp-color.svg';
import kimi from '../../assets/product/agents/kimi.svg';

export const PRODUCT_NAME = 'Meshy DCC Core';
export const PRODUCT_SHORT_NAME = 'DCC Core';
export const WEBSITE_URL = 'https://www.meshy.ai';
export const MESHY_LOGO = meshyLogo;
export const MESHY_ICON = meshyIcon;

/// `mono` logos are white; the light theme inverts them.
export type Logo = { src: string; mono?: boolean };

export const DCC_NAMES: Record<string, string> = {
  blender: 'Blender',
  unity: 'Unity',
  maya: 'Maya',
  godot: 'Godot',
  unreal: 'Unreal Engine',
  houdini: 'Houdini',
  zbrush: 'ZBrush',
  substance3d_painter: 'Substance 3D Painter',
  roblox: 'Roblox Studio',
  sketchup: 'SketchUp',
  touchdesigner: 'TouchDesigner',
  freecad: 'FreeCAD',
  openscad: 'OpenSCAD',
  'material-maker': 'Material Maker',
  openusd: 'OpenUSD',
  '3dsmax': '3ds Max',
  c4d: 'Cinema 4D',
  omniverse: 'Omniverse',
  substance3d_designer: 'Substance 3D Designer',
  marmoset: 'Marmoset Toolbag',
  mari: 'Mari',
  katana: 'Katana',
  mobu: 'MotionBuilder',
  photoshop: 'Photoshop',
};

export { DCC_LOGOS } from '../../platform/dcc-logos';

/// Minimum host versions the shipped connectors support.
export const DCC_REQUIREMENTS: Record<string, { min: string; max?: string }> = {
  blender: { min: '4.5' },
  unity: { min: '2018.4' },
  godot: { min: '4.4' },
  unreal: { min: '5.0' },
  maya: { min: '2023' },
  zbrush: { min: '2026.1' },
  freecad: { min: '1.0', max: '1.1' },
  'material-maker': { min: '1.7' },
  houdini: { min: '20.5' },
  substance3d_painter: { min: '10.0' },
  openscad: { min: '2021.01' },
  c4d: { min: '2023' },
  '3dsmax': { min: '2023' },
  touchdesigner: { min: '2025' },
  sketchup: { min: '2021' },
};

export const AGENT_LOGOS: Record<string, Logo> = {
  'claude-code': { src: claudeCode },
  codex: { src: codex },
  cursor: { src: cursor, mono: true },
  'gemini-cli': { src: geminiCli },
  'github-copilot': { src: copilot, mono: true },
  opencode: { src: opencode, mono: true },
  windsurf: { src: windsurf, mono: true },
  'kiro-cli': { src: kiro },
  trae: { src: trae },
  'trae-cn': { src: trae },
  'qwen-code': { src: qwen },
  codebuddy: { src: codebuddy },
  openclaw: { src: openclaw },
  'hermes-agent': { src: hermes, mono: true },
  cline: { src: cline, mono: true },
  goose: { src: goose, mono: true },
  antigravity: { src: antigravity },
  'antigravity-cli': { src: antigravity },
  pi: { src: pi, mono: true },
  amp: { src: amp },
  'kimi-code-cli': { src: kimi, mono: true },
};

export function dccName(dccType: string): string {
  return DCC_NAMES[dccType] ?? dccType;
}
