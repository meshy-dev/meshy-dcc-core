import blender from '../assets/product/dcc/Blender-color.svg';
import unity from '../assets/product/dcc/Unity-icon.svg';
import godot from '../assets/product/dcc/GODOT-color.svg';
import unreal from '../assets/product/dcc/Unreal-color.svg';
import maya from '../assets/product/dcc/Maya-color.svg';
import max from '../assets/product/dcc/3DSMax-color.svg';
import omniverse from '../assets/product/dcc/Omniverse-color.svg';
import roblox from '../assets/product/dcc/roblox-white.svg';
import zbrush from '../assets/product/dcc/ZBrush-color.svg';
import houdini from '../assets/product/dcc/Houdini-color.png';
import painter from '../assets/product/dcc/SubstancePainter-color.png';
import freecad from '../assets/product/dcc/FreeCAD-color.png';
import openscad from '../assets/product/dcc/OpenSCAD-color.png';
import materialMaker from '../assets/product/dcc/MaterialMaker-color.png';
import cinema4d from '../assets/product/dcc/Cinema4D-color.png';
import openusd from '../assets/product/dcc/OpenUSD-color.svg';
import sketchup from '../assets/product/dcc/SketchUp-color.svg';
import touchdesigner from '../assets/product/dcc/TouchDesigner-color.png';

// Square canvases keep the visible marks near 90% of each slot, with
// a little more room around solid tiles. Monochrome SVGs follow color-scheme.
export const DCC_LOGOS: Record<string, string> = {
  blender,
  unity,
  godot,
  unreal,
  maya,
  '3dsmax': max,
  omniverse,
  roblox,
  c4d: cinema4d,
  openusd,
  sketchup,
  touchdesigner,
  zbrush,
  houdini,
  substance3d_painter: painter,
  freecad,
  openscad,
  'material-maker': materialMaker,
};
