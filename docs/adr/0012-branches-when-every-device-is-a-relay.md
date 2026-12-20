---
status: accepted
date: 2026-12-19
---

# A removed device cannot win a split

Every member may change the mesh, and when two change it at once the devices compare the branches and agree on one (ADR 0007). That order rewards the longer branch. With outside relays this was safe enough: a removed device could publish commits, but the others had already moved on. With a relay in every device (ADR 0011), a stolen device can keep its own branch to itself, add commits for as long as it likes, and present it later as the longer one, undoing its removal and removing everyone else.

In a mesh with built-in relays only commits by devices that were members at the fork count, and none by a device the other branch removes. A removal counts only when whoever made it was a member at the fork and is not removed on the other branch, so a stolen device cannot silence the others by removing them all. Each device keeps the branches it knows as a tree, with the state after every commit, and picks the winner from all of them. Devices with the same messages therefore agree, whatever order the messages came in. Removals that a split undid anyway are made again by the members that remember them, unless the device was added back on purpose. A device that cannot know, because it was readmitted, asks the others.

The rule starts with the component that marks the switch, read from the state at the fork, so devices before and after 0.11.0 never compare the same two branches by different rules.

## Considered options

- **Only one or some devices may change the mesh**: closes the remaining hole (below), but a mesh whose only admin is lost is lost too. Every device being able to manage the mesh is a promise of the product.
- **The earlier commit wins by its time**: times are the sender's own claim.
- **Depth without a removed device's commits (chosen)**: needs nothing new in the messages.

- **Replaying the other branch each time (tried first)**: a device cannot replay its own commits, and what a replay finds depends on the order the messages came in. In a random test of six devices making changes at the same moment, 3 to 6 in 100 meshes stayed split. With the tree, none of 1,500 did.

## Consequences

- If a stolen device and one of its owner's devices remove each other at the same moment, and no third device has been heard from, both branches count nothing and the tie is broken by key. The stolen one can win.
- The stolen device needs more devices on its side than know of its removal: the word of members that never heard of it counts for the branch they are on.
- Up to 32 commits of other branches are kept, each with the state it made. Whoever made the most of them loses its oldest first.
- A removal made by a device that was itself removed is not made again: a stolen device cut off from the rest could otherwise remove them all after losing.
- When nobody can say whether a device was added back, it is removed. Adding it again takes a minute; a removed device kept by mistake may go unnoticed. The device that asks makes the removal itself, so nobody else acts on its word alone.
