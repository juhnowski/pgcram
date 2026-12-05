# pgcram — Technical Support & Maintenance Policy

**Version:** 1.0.0  
**Copyright Holder:** Ilya Aleksandrovich Iukhnovskii  

---

## 1. Scope of Support

Technical support and software maintenance are provided to commercial licensees and OEM partners under an active License Agreement. Community users evaluating **pgcram** under BSL 1.1 may report issues via the public GitHub issue tracker.

## 2. Support Channels & Hours

* **Support Channels:** Official email channel specified in the License Agreement and private GitHub repository for commercial partners.
* **Standard Business Hours:** Monday through Friday, 09:00 to 18:00 (MSK / UTC+3), excluding public holidays of the Russian Federation.

## 3. Incident Severity & Response Times (SLA)

| Severity Level | Definition | Target Initial Response |
| :--- | :--- | :--- |
| **P1 — Critical** | Complete production outage, inaccessible block device, or suspected data corruption. | Within 4 business hours |
| **P2 — High** | Severe performance degradation (IOPS/latency) or failure of snapshot/GC operations with no workaround. | Within 8 business hours |
| **P3 — Medium** | Non-critical bug, CLI reporting issue, or configuration error with an available workaround. | Within 2 business days |
| **P4 — Low** | Feature requests, documentation clarifications, and architectural consultations. | Within 5 business days |

## 4. Diagnostic Bundle Requirements

When submitting a technical support request, please include:
1. Version output (`pgcram-cli --version`) and Linux kernel version (`uname -a`).
2. Current device status and statistics (`pgcram-cli status` and `pgcram-cli stats`).
3. Relevant service logs (`journalctl -u pgcram@0 --since "1 hour ago"`).
4. Hardware topology summary (CPU model, RAM capacity, NVMe/SAN backing device details).

## 5. Updates & Release Lifecycle

* **Patch Releases (`1.0.x`):** Include bug fixes, security patches, and performance tuning; backwards-compatible with existing on-disk extent formats.
* **Minor Releases (`1.x.0`):** Introduce new compression codecs, telemetry exporters, and CLI features.
