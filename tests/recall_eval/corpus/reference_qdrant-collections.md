---
name: qdrant-collections
description: Qdrant keeps one collection per tenant
metadata:
  type: reference
---
Qdrant holds one collection per tenant. The vector search leg queries it with bge-m3 embeddings and returns a cosine score for each memory.
