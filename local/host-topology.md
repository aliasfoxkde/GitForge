# GitForge host topology (recorded 2026-12-01)

Both hosts mount the shared btrfs `/nas` (SWARMONE: `/nas`, 17T; Fedora: `/nas`, 17T, 46% used).

| Host | IP | Role | SSH alias |
|------|----|------|-----------|
| SWARMONE (this box) | 192.168.0.201 (primary), 192.168.1.201 | NAS/coordinator host; currently runs production GitForge from `releases/gitforge-current/` (api:8080, ci, git-server, runner). btrfs `/nas`. | (local) |
| Fedora | 192.168.0.202 / 192.168.1.202 | Build/task host (already runs its own standalone GitForge at `/home/mkinney/work/gitforge-current`). Root `/` is 94% full (120G free); `/nas` is 17T / 8.9T free. | `fedora0` (192.168.0.202), `fedora` (192.168.1.202) |
| T5500 | 192.168.0.203 | Other host (not yet explored). | `t5500` |

SSH: key-based auth (`~/.ssh/id_ed25519`). Username `mkinney` on all hosts.
Do NOT commit this file; it holds topology only, no secrets.

Note: password for hosts was supplied by the operator 2026-12-01; it is intentionally NOT
stored here. SSH must go through the key, not a password.
