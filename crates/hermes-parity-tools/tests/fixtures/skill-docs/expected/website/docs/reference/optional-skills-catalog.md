---
sidebar_position: 9
title: "Optional Skills Catalog"
description: "Optional skills in the Reformed Agent repository and how to install them"
---

# Optional Skills Catalog

Optional skills live under `optional-skills/` in the Reformed Agent repository and are **not active by default**. Install one from this repository by its path, as each skill's page shows:

```bash
reformed skills install yungSNAT/reformed-agent/optional-skills/<category>/<skill>
```

For example:

```bash
reformed skills install yungSNAT/reformed-agent/optional-skills/blockchain/solana
reformed skills install yungSNAT/reformed-agent/optional-skills/mlops/flash-attention
```

This fetches the skill from that path on the repository's default branch on GitHub.

An `official/<category>/<skill>` name installs from upstream's [`NousResearch/hermes-agent`](https://github.com/NousResearch/hermes-agent) repository instead: `reformed` looks the name up in upstream's skills index, then fetches `skills/<category>/<skill>` or `optional-skills/<category>/<skill>` from that repository's default branch. Upstream's copy can differ from the one shown here, and some skills listed here are not in upstream's repository.

Each skill below links to a page with its full definition. The commands, `~/.hermes` paths and Python inside a skill are the skill's own instructions, written for upstream Hermes Agent.

To uninstall:

```bash
reformed skills uninstall <skill-name>
```

## blockchain

| Skill | Description |
|-------|-------------|
| [**findmy**](/user-guide/skills/optional/blockchain/blockchain-findmy) | Optional duplicate name |
| [**solana**](/user-guide/skills/optional/blockchain/blockchain-solana) | . Starts with a period |

---

## Contributing Optional Skills

To add a new optional skill to the repository:

1. Create a directory under `optional-skills/<category>/<skill-name>/`
2. Add a `SKILL.md` with standard frontmatter (name, description, version, author)
3. Include any supporting files in `references/`, `templates/`, or `scripts/` subdirectories
4. Submit a pull request — the skill will appear in this catalog and get its own docs page once merged
