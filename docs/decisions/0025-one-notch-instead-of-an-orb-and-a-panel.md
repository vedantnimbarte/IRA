# 0025 — One notch instead of an orb and a panel

**Status:** accepted
**Date:** 2027-01-01

## Context

[0022](0022-the-orb-is-the-websites.md) put the website's orb in the bottom-left
corner of the screen, and [0024](0024-the-corner-shows-only-during-a-turn.md)
left one panel in the top-left. Two windows in two corners said one thing
between them: the orb by how it moved, the panel in words. Both wore the
website's look, which suits a page and is a lot to have over your work all day.

## Decision

One notch on the edge of the screen replaces both. Idle it is a lip, 132 by 10.
It opens by itself for a turn and for eight seconds after, and under the pointer
at any time. It says everything in words. Black, white and one accent: amber
when she needs you, red when something failed.

**It is the talk control**, as the orb was: a click takes the floor or
interrupts. The gear is now the word Settings.

**It moves along three edges.** Dragged, it goes to the nearest of top, left and
right, and its place is kept as an edge and a fraction of it, so it means the
same on another monitor. Not the bottom, which is the taskbar's.

**The window never changes size.** It is as large as the notch gets, and clear
where the notch is not. Windows hit-tests a layered window by alpha, so the
clear part takes no clicks, and growing is a matter of drawing.

## Consequences

0013's reasons stand: it is drawn, and it reads the same broadcast. What 0022
and 0023 drew is gone, and with it the code that rendered the icon. The icon
files stay as they are. The orb lives on, on the website and on the page at
`127.0.0.1:8180`.

A lip at the top centre covers a little of a maximised window's title bar. That
is what dragging it is for.

Idle and unchanged, it is not drawn at all. The orb was redrawn thirty times a
second all day.

## What would change this

Wanting it on macOS, whose own notch is where this belongs.
