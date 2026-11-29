# Kubernetes

> Verified against `101895d` on 2026-11-27. **Status:** Implemented (manifests), with one upstream
> blocker: they reference the image `vikram:latest`, and the committed `Dockerfile` does not build
> until `vendor/` is copied into it — see `docs/docker.md`. A full operator guide (config rollout,
> gateway enablement, design notes) lives in `k8s/README.md`; this page is the short path.

## What gets deployed

| File | Object | Role |
|---|---|---|
| `k8s/namespace.yaml` | Namespace `vikram` | Pod Security Admission `restricted` |
| `k8s/pvc.yaml` | PVC `vikram-data`, 5Gi RWO | `vikram.db`, `config.json`, `.env`, the daemon lock |
| `k8s/configmap.yaml` | ConfigMap `vikram-config` | `config.json`, seeded onto the PVC once by an init container |
| `k8s/secret.yaml` | Secret `vikram-secrets` | **placeholder** (`OPENAI_API_KEY: REPLACE_ME`) |
| `k8s/deployment.yaml` | Deployment `vikram` | the **daemon**: `vikram daemon start --foreground`, 1 replica, `Recreate` |
| `k8s/service.yaml` | Service `vikram` | inert until you switch the workload to `vikram gateway` |

The pod does **not** run the TUI. The container command is
`["/usr/bin/tini","--","vikram","daemon","start","--foreground"]`, because the TUI refuses a
non-TTY (`crates/vikram-cli/src/terminal.rs`) and would crash-loop. A bare `kubectl apply` of the
Deployment therefore gives you a daemon, not a console.

## 1. Build and load or push the image

```sh
# requires the `COPY vendor ./vendor` fix described in docs/docker.md
docker build -t vikram:latest .

# direct-to-node (kind / minikube), keeping imagePullPolicy: IfNotPresent
kind load docker-image vikram:latest --name <cluster>
minikube image load vikram:latest

# or push to a registry and point the manifests at it
docker tag vikram:latest registry.example.com/vikram:0.1.0
docker push registry.example.com/vikram:0.1.0
```

## 2. Apply

```sh
kubectl apply -k k8s/            # includes the placeholder Secret — see the warning below

# or, without kustomize, and creating the Secret out of band:
kubectl apply -f k8s/namespace.yaml
kubectl create secret generic vikram-secrets \
  --from-literal=OPENAI_API_KEY=sk-... -n vikram
kubectl apply -f k8s/configmap.yaml -f k8s/pvc.yaml -f k8s/deployment.yaml
```

`k8s/secret.yaml` carries `REPLACE_ME` by design. Applying it through `kustomization.yaml`
**overwrites a real key** someone created out of band. Either remove it from the kustomization
first, or use the `-f` list above and never apply that file.

## 3. Verify

```sh
kubectl -n vikram rollout status deploy/vikram --timeout=120s
kubectl -n vikram logs deploy/vikram -f

# the probes check only that the binary runs as uid 1000
kubectl -n vikram exec deploy/vikram -- vikram --version
kubectl -n vikram exec deploy/vikram -- vikram daemon status
kubectl -n vikram exec deploy/vikram -- vikram daemon health

# config is seeded onto the volume, not mounted from the ConfigMap
kubectl -n vikram exec deploy/vikram -- cat /data/vikram/config.json
```

A pod that is Running and Ready with 401s in the log means the placeholder key is still in place.
The probes pass either way, by design: a provider outage must not restart a healthy pod.

## 4. Interact with a session in the pod

`kubectl exec` bypasses the entrypoint, so you can start a second process in the running container:

```sh
# one-shot turn (appends to the same session store)
kubectl -n vikram exec deploy/vikram -- vikram chat "hello"

# interactive TUI from your terminal, if you want it
kubectl -n vikram exec -it deploy/vikram -- vikram
```

Both processes share `VIKRAM_HOME=/data/vikram`, so a TUI attached this way writes the same
database as the daemon. That is fine for a quick look; it is not a second replica.

## Notes

- **One replica, always.** SQLite plus an exclusive daemon lock
  (`$VIKRAM_HOME/daemon/daemon.lock`). `Recreate`, not RollingUpdate, because the PVC is RWO.
- **`config.json` lives on the PVC**, not the ConfigMap mount: the runtime rewrites it when a mode
  or model changes, and a ConfigMap mount is read-only. Editing `configmap.yaml` and re-applying
  changes nothing on a running pod — see `k8s/README.md` §6 for the rollout dance.
- **The OS sandbox is inactive** in the image (no `bubblewrap`); `security.sandbox` degrades to
  pass-through and the container boundary is the real containment.
- The Service is inert: the daemon opens no socket. Ingress only exists for `vikram gateway` with
  `GATEWAY_WEBHOOK_BIND` set and a webhook platform configured.
- `kubectl delete -k k8s/` leaves the PVC behind on purpose.
