# Running gnerkulfloot on Kubernetes

The shop is one stateless binary over one Postgres database, so it scales by
running more copies of the same pod. Nothing here is specific to a cloud: it is
plain Kubernetes objects, applied with `kubectl` or `kustomize`.

```sh
cp secret.example.yaml secret.yaml   # fill it in, keep it out of git
kubectl apply -f secret.yaml
kubectl apply -k .
```

## What is here

| File | What it does |
|---|---|
| `configmap.yaml` | `gnerkulfloot.toml`, mounted read-only at `/etc/gnerkulfloot`. |
| `secret.example.yaml` | Template for the database URL, object-storage keys and payment keys. |
| `deployment.yaml` | The pods: probes, resource requests, non-root security context. |
| `service.yaml` | ClusterIP on port 80, pointing at the container's 8080. |
| `hpa.yaml` | Scales 2 to 10 pods on CPU. |
| `pdb.yaml` | Keeps at least one pod during a node drain. |

## Three things that matter more than the YAML

**Object storage is not optional above one replica.** The `local` storage
adapter writes images to the pod's own filesystem. With two pods, an image
uploaded through one 404s from the other, intermittently, depending on which pod
the Service picks. `configmap.yaml` sets `storage.adapter = "s3"` for this
reason; point it at S3, R2, Spaces or MinIO in the Secret.

**Set `trusted_proxies` to the pod CIDR.** Behind an ingress controller, the
peer address every request arrives from is another pod. Without this, per-IP
rate limiting counts the ingress rather than the shopper, and all of them share
one bucket. Do not widen it to `0.0.0.0/0`: that lets any client claim any
address via `X-Forwarded-For`.

**The probes are not interchangeable.** `/readyz` touches the database;
`/healthz` only reports that the process is alive. Readiness points at `/readyz`
so a pod that loses Postgres leaves the Service's endpoints instead of serving
errors. Liveness points at `/healthz`, because pointing it at `/readyz` would
restart every pod in the cluster during a database blip, turning a brief outage
into a long one. The startup probe absorbs the first boot, where embedded
migrations run before the port opens.

## Scaling beyond CPU

`hpa.yaml` scales on CPU, which is the metric every cluster has without extra
components. Correctness does not depend on the replica count: stock is reserved
with a conditional `UPDATE` inside the order transaction, so two pods racing for
the last unit still produce exactly one sale.

Two things do improve with Redis configured (`[redis]` in the config file):
rate-limit counters become global instead of per-pod, and singleton background
jobs take a distributed lock so only one pod runs each. Neither is required for
correct selling, per AGENTS.md.
