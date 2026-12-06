---
name: firewall-rules
description: Docker firewall rules
metadata:
  type: project
---
Filter container traffic in the DOCKER-USER chain, not INPUT, and never run iptables-save while Docker is running.
