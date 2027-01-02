---
title: Managing Kanidm Clusters
weight: 30100
indent: true
---

# Managing Kanidm Clusters

Deploy and operate Kanidm identity management clusters on Kubernetes using the `Kanidm` Custom
Resource Definition (CRD). Kaniop provides a cloud-native abstraction for managing the complete
Kanidm lifecycle—from initial deployment through scaling and certificate rotation.

## Key Capabilities

- **Declarative deployment**: Define cluster topology in YAML; Kaniop handles StatefulSets,
  Services, and certificates.
- **High availability**: Multi-replica configurations with different groups of replica roles and
  topologies.
- **Zero-touch certificate management**: Automated generation, distribution, and renewal of
  replication TLS certificates.
- **External node federation**: Seamlessly integrate external Kanidm instances into your Kaniop
  cluster.
- **Safe upgrades**: Automated upgrade checks and rolling upgrades with minimal downtime.

## Basic Kanidm Cluster

Here's a simple Kanidm cluster configuration. You can reference the complete example at
[`examples/kanidm.yaml`](https://github.com/pando85/kaniop/blob/{{KANIOP_VERSION}}/examples/kanidm.yaml):

```yaml
apiVersion: kaniop.rs/v1beta1
kind: Kanidm
metadata:
  name: my-idm
spec:
  domain: my-idm.localhost
  replicaGroups:
    - name: default
      replicas: 1
```

Notice that this configuration requires a TLS certificate with the name `my-idm-tls`.

The operator tracks the content of this TLS secret: a hash of it is injected into the pod
template, so a certificate renewal (e.g. performed by cert-manager) automatically triggers a
rolling restart of the Kanidm pods. This is required because kanidmd only reads its TLS
material at startup. For the renewal to be detected immediately, the secret must be of type
`kubernetes.io/tls` (the default for cert-manager and `kubectl create secret tls`); other
secret types are only picked up on the next periodic reconciliation.

## Pod Annotations

Set annotations on the generated StatefulSet Pod templates with `spec.podAnnotations`.
Annotations set on a replica group under `spec.replicaGroups[].podAnnotations` override
top-level entries with the same key:

```yaml
spec:
  podAnnotations:
    backup.velero.io/backup-volumes: kanidm-data
    example.com/team: identity
  replicaGroups:
    - name: default
      replicas: 1
      podAnnotations:
        example.com/team: platform
```

The operator-managed `kanidm.kaniop.rs/tls-secret-hash` annotation always takes
precedence over user-provided values.

## Pod and StatefulSet Labels

Set `spec.podLabels` to label Pod templates for NetworkPolicies or monitoring.
Set `spec.statefulSetLabels` to label the StatefulSet objects themselves.
The two maps are independent.

```yaml
spec:
  podLabels:
    example.com/network-policy: identity
  statefulSetLabels:
    example.com/team: platform
  replicaGroups:
    - name: default
      replicas: 1
      podLabels:
        example.com/network-policy: internal
      statefulSetLabels:
        example.com/workload: identity
```

Per-replica-group entries override top-level entries with the same key.
An empty or omitted group map inherits the top-level labels.
Operator-managed labels always take precedence. Custom labels are never
added to the immutable StatefulSet selector. Changing Pod labels can
trigger a normal rolling update, not StatefulSet recreation.
StatefulSet-only labels do not change the Pod template.

## Pod Priority

Use `spec.priorityClassName` to assign a Kubernetes PriorityClass to all Kanidm
server pods. A replica group can override it with its own `priorityClassName`:

```yaml
spec:
  domain: idm.example.com
  priorityClassName: platform-high
  replicaGroups:
    - name: default
      replicas: 1
      priorityClassName: platform-critical
```

The named PriorityClasses must already exist in the cluster. If both fields are
omitted, Kubernetes uses its default priority. An explicit empty string on a
replica group overrides the cluster-wide class and restores Kubernetes' default
priority for that group. Kubernetes resolves the numeric priority during Pod
admission; Kaniop does not set it. Changing the effective class changes the
StatefulSet Pod template and is subject to its normal rollout behavior.

Set the separate Helm value `priorityClassName` to assign a PriorityClass to the
Kaniop operator Deployment itself.

## Storage

By default, the Kanidm data volume is backed by an
[EmptyDir](https://kubernetes.io/docs/concepts/storage/volumes/#emptydir). Set
`spec.storage` to configure a persistent volume for all replica groups, or set
`storage` on an individual replica group to override the top-level configuration
for that group only. A per-group `storage` is used as a complete replacement for
`spec.storage`; the two are not merged field by field. Groups without their own
`storage` continue to use `spec.storage`.

```yaml
spec:
  storage:
    volumeClaimTemplate:
      spec:
        accessModes: ["ReadWriteOnce"]
        storageClassName: standard
        resources:
          requests:
            storage: 1Gi
  replicaGroups:
    - name: site-a
      replicas: 1
      storage:
        volumeClaimTemplate:
          spec:
            accessModes: ["ReadWriteOnce"]
            storageClassName: fast
            resources:
              requests:
                storage: 10Gi
    - name: site-b
      replicas: 1
```

In this example `site-a` uses the 10Gi `fast` volume, while `site-b` falls back
to the 1Gi `standard` volume from `spec.storage`. The PVC storage size
(`volumeClaimTemplate.spec.resources.requests.storage`) can be increased to expand
the underlying PVCs, provided the storage class supports volume expansion. This allows
GitOps workflows to reflect PVC resizing without creating permanent drift.

When you increase the storage size, the operator patches the existing PVCs and recreates
the StatefulSet with orphan deletion propagation so running pods and their PVCs are not
deleted. The recreated StatefulSet adopts the existing pods via label selector and the
existing PVCs by name, so there is no pod restart. If the Kubernetes cluster natively
supports StatefulSet `volumeClaimTemplate` updates, the operator uses that path instead.

If the storage class does not support volume expansion, the operator reports a
`StorageExpansion=False` condition (reason `VolumeExpansionNotSupported`) on the Kanidm
status and does not retry the expansion. The condition is cleared when the spec changes
(generation bumps), so a new expansion attempt is made on the next reconciliation.

Storage decreases are not supported because PVCs cannot be shrunk. Attempts to decrease
the storage size will be rejected by the operator with a clear error message.

Other storage fields (type, storage class, access modes, etc.) are immutable after
creation and enforced by Kubernetes at the StatefulSet level. Attempts to change these
fields will be rejected when the operator applies the StatefulSet update. Groups are
matched by name, so reordering them and editing unrelated fields is allowed.

New replica groups can choose their own storage when they are added. When
replication is enabled, every replica group's effective storage must use a
`volumeClaimTemplate` without an `emptyDir` or `ephemeral` option taking precedence.
If the old group is PVC-backed, you can migrate to a new group with a distinct
name before decommissioning it. If the old group uses `emptyDir` or `ephemeral`,
plan a migration to a separate Kanidm cluster instead. Recreating a group with
its old name can reuse retained PVCs and is not a supported migration method.
Before upgrading, check any replicated cluster configured with overlapping
storage options: older charts could accept a PVC template alongside an option
that takes precedence, but the new admission policy rejects that configuration.

The backup and restore controllers check that the primary replica group's
effective storage is PVC-backed before proceeding.

## Outgoing Email

Set `spec.mailSender` on a `Kanidm` resource to deploy a single
`kanidm-mail-sender` instance. For SMTP relays that require authentication, create a
Kubernetes Secret in the same namespace with `username` and `password` keys, then configure:

```yaml
spec:
  mailSender:
    relay: smtps://smtp.example.com:465
    credentialsSecret:
      name: smtp-credentials
    fromAddress: kanidm@example.com
    queuePollIntervalSeconds: 5
```

### Mail sender security context

The generated mail-sender container defaults to `allowPrivilegeEscalation: false`
and `capabilities.drop: ["ALL"]`. It defaults to `runAsNonRoot: true` and
`seccompProfile.type: RuntimeDefault` when these settings are not already
specified at pod level. The existing pod-level `spec.securityContext` and
default UID (65534 when no pod security context is supplied) are unchanged.

Use `spec.mailSender.securityContext` to customize the container independently
of the Kanidm server. Omitted fields keep their defaults, including omitted
fields inside `capabilities`. Explicit overrides must still comply with the
namespace's Pod Security policy.

```yaml
spec:
  mailSender:
    relay: smtps://smtp.example.com:465
    fromAddress: kanidm@example.com
    securityContext:
      readOnlyRootFilesystem: true
```

A read-only root filesystem remains opt-in; verify that your tools image supports
it. The pod must also have a non-root identity compatible with the selected image.

Inspect `status.mailSender.ready`, `status.mailSender.reason` and
`status.mailSender.message` for rollout progress and Deployment controller
failures, including Pod Security Admission rejections. A ready Deployment does
not by itself verify SMTP connectivity or delivery.

To suppress routine empty-queue INFO messages, set the optional
`spec.mailSender.logLevel` field to `warn`:

```yaml
spec:
  mailSender:
    relay: smtps://smtp.example.com:465
    credentialsSecret:
      name: smtp-credentials
    fromAddress: kanidm@example.com
    logLevel: warn
```

Accepted levels are `trace`, `debug`, `info`, `warn`, `error`, and `off`.
Kaniop sets `RUST_LOG` on the `kanidm-mail-sender` container only when the
field is present. Leaving it unset preserves the application's existing
default. Changing or removing the field changes the Deployment Pod template,
triggering a rollout without regenerating the mail-sender API token.

For a trusted SMTP relay that does **not** require SMTP AUTH (such as a
network-restricted in-cluster Postfix relay), omit `credentialsSecret`:

```yaml
spec:
  mailSender:
    relay: smtp://postfix-relay.default.svc.cluster.local:587
    fromAddress: kanidm@example.com
```

Kaniop omits `mail_username` and `mail_password` from the generated mail sender
configuration when `credentialsSecret` is absent. Existing authenticated
configurations keep working unchanged. TLS is still required: `smtp://`
uses STARTTLS and `smtps://` uses implicit TLS. For unauthenticated relays,
restrict SMTP access with appropriate network policies or relay-side access
controls.

The poll interval is in **seconds** (5 by default). Kaniop configures a Kanidm service
account, its API token, the mail-sender configuration Secret, and the Deployment automatically.

### Trusting a private CA for the Kanidm endpoint

If the public Kanidm HTTPS endpoint uses a private PKI, put the PEM-encoded CA
certificate (or bundle) in a ConfigMap in the same namespace as the `Kanidm` resource.
For example:

```bash
kubectl -n identity create configmap kanidm-ca --from-file=ca.crt=./ca.crt
```

Then configure the mail sender to trust that CA:

```yaml
spec:
  mailSender:
    relay: smtps://smtp.example.com:465
    credentialsSecret:
      name: smtp-credentials
    fromAddress: kanidm@example.com
    caBundleRef:
      name: kanidm-ca
      key: ca.crt
```

Kaniop mounts this file read-only and sets `ca_path` in the mail sender's
Kanidm client configuration. Certificate and hostname verification remain enabled.
Without `caBundleRef`, the mail sender keeps its normal TLS trust configuration.

The CA reference applies to **mail sender → Kanidm HTTPS** connections, not the
separate SMTP relay's certificate. The ConfigMap is not managed by Kaniop. When the selected PEM key changes,
Kaniop detects the ConfigMap update and rolls the mail-sender Deployment to
reload TLS trust. Unrelated ConfigMap keys do not trigger a rollout. If a
referenced ConfigMap or PEM key is missing or invalid, reconciliation reports an
error rather than deploying an unusable trust configuration.

### Trusting a private CA for the SMTP relay

If the SMTP relay uses a certificate signed by a private CA, supply a PEM bundle
through `spec.mailSender.smtpCaBundleRef`:

```yaml
spec:
  mailSender:
    relay: smtp://smtp-relay.default.svc.cluster.local:587
    fromAddress: kanidm@example.com
    smtpCaBundleRef:
      name: smtp-relay-ca
      key: ca.crt
```

The referenced ConfigMap must exist in the Kanidm namespace. Kaniop validates
its PEM certificate content, mounts the selected key read-only, and configures
`SSL_CERT_FILE` for the mail-sender process. It also sets
`SSL_CERT_DIR=/etc/ssl/certs` so `rustls-native-certs` continues to load
public system roots as well as the private CA. TLS certificate and hostname
verification remain enabled for SMTP STARTTLS and implicit TLS.

This relies on `rustls-native-certs` loading both variables, which 0.7 and
later do (the `kanidm/tools:1.12.1` image bundles 0.8.5). Builds using
`rustls-native-certs` 0.6.x read only `SSL_CERT_FILE` and ignore
`SSL_CERT_DIR`; if you pin a custom image that old, include the system
roots in the referenced bundle itself.

`smtpCaBundleRef` is separate from the existing `caBundleRef`: the latter
continues to set Kanidm's HTTPS client `ca_path` only. The two references can
point to different ConfigMaps and PEM keys, and updating either selected key
triggers a mail-sender Pod rollout. When `smtpCaBundleRef` is omitted,
Kaniop leaves SMTP trust environment variables unset, preserving the previous
behavior. The additional SMTP CA is loaded into the process-wide certificate
trust configuration, not isolated to a single connection.

The default `kanidm/tools` image uses `/etc/ssl/certs` for system roots. If
you override `spec.mailSender.image`, ensure the custom image also provides
system certificates at that path, or use an image with a compatible trust store.

### Mail sender image selection

By default, Kaniop follows Kanidm's **Docker Hub release convention**:
`kanidm/server:<tag>` uses `kanidm/tools:<tag>`. The tag is taken from
`spec.image` (for example, `1.11.2`), but the server image's `@sha256:...`
digest is **never inherited** because the tools image has a different digest.

The only other translation is for [Kubidm](#kubidm-server-images):
`ghcr.io/pando85/kubidmd:<tag>` uses `ghcr.io/pando85/kubidm-tools:<tag>`.
The default does not implement any other registry-specific image
translation. Set `spec.mailSender.image` to **any desired image reference**
(including a private mirror or an independently pinned tools digest) to
override the derived image completely:

```yaml
spec:
  image: kanidm/server:1.11.2@sha256:<server-digest>
  mailSender:
    relay: smtps://smtp.example.com:465
    credentialsSecret:
      name: smtp-credentials
    fromAddress: kanidm@example.com
    image: kanidm/tools:1.11.2@sha256:<tools-digest>
```

When `spec.image` has only a digest without a version tag, Kaniop cannot
infer the tools release version; in that case `spec.mailSender.image` is
required.

A ready mail-sender Deployment can deliver messages already queued by Kanidm.
Kaniop's person controller currently creates credential reset links in Kubernetes
Events; it does **not** automatically send those links by email (see
[issue #1109](https://github.com/pando85/kaniop/issues/1109)).

### Image references across Kanidm components

Kanidm container images are not interchangeable, even when they share a version
tag. Kaniop handles them as follows:

| Component | Image reference | Digest and override behavior |
| --- | --- | --- |
| Kanidm server StatefulSet | `spec.image` (default `kanidm/server:latest`) | Used verbatim, including a pinned digest; an explicit `spec.containers` override for container `kanidm` takes precedence (advanced/unsupported customization). |
| Kanidm mail sender | `spec.mailSender.image`, otherwise `kanidm/tools:<server-tag>` (`ghcr.io/pando85/kubidm-tools:<server-tag>` for Kubidm) | The derived image uses the server **tag only**, never its digest. The explicit mail sender image is used verbatim. |
| `KanidmRestore` restore/verify and safety-backup Jobs | `KanidmRestore.spec.restoreImage` | Used verbatim; for safety, the reference must match the target `Kanidm.spec.image` exactly and must be immutable (versioned or digest-pinned). |
| Backup transfer and discovery Jobs | Kaniop data-mover image | Independent of the Kanidm server and tools images. |
| Replication-config init container | Rash image | Independent of the Kanidm server and tools images; not derived from either. |

The Kanidm upgrade/version checks parse an image tag without its
`@sha256:...` digest or registry port. An image reference containing only
a digest has **no tag** to infer; this does not change the image supplied
directly to Kubernetes.

### Kubidm server images

[Kubidm](https://github.com/pando85/kubidm) is a drop-in fork of Kanidm: an
existing Kanidm cluster migrates by changing only `spec.image` to
`ghcr.io/pando85/kubidmd:<tag>`. A Kubidm release is versioned after the
upstream series it ships, one minor series ahead of the Kanidm release it
replaces (Kanidm 1.12.x upgrades to Kubidm 1.13.x). For images of the official
`ghcr.io/pando85/kubidmd` repository, the client SDK compatibility check
therefore accepts the same major version and up to one minor version newer than
the operator's Kanidm client. The upgrade pre-check still allows a single minor
series step, so migrate from the latest Kanidm series supported by the operator.
The mail sender and RADIUS images default to their Kubidm counterparts
(`ghcr.io/pando85/kubidm-tools` and `ghcr.io/pando85/radius`).

### Disabling upgrade checks

Setting `spec.disableUpgradeChecks: true` explicitly bypasses Kaniop's
pre-upgrade and client SDK compatibility checks. This should be used only
when the operator cannot validate an intended upgrade.

Kaniop still reports `status.version.imageTag` so features such as remote
backup transport can operate. The status reflects the StatefulSet image tag
(or the desired image tag before a StatefulSet exists); it reports
`upgradeCheckResult: skipped` and `compatibilityResult: not_checked`
rather than incorrectly claiming that those checks passed.

Remote backup manifests require a non-empty `kanidmVersion`. For a
digest-only server image without an explicit tag, Kaniop cannot infer this
version; backup transport remains deferred rather than inventing metadata.
Use a version-tagged reference (which may also include a digest) when
enabling the transport.

## Security Context Configuration

For production deployments, it's recommended to configure security contexts to comply with
Kubernetes [Pod Security Standards](https://kubernetes.io/docs/concepts/security/pod-security-standards/)
at the **restricted** level. This ensures your Kanidm deployment follows security best practices
and can run in clusters enforcing strict security policies.

### Recommended Configuration

To meet PSA:restricted requirements, configure both pod-level and container-level security contexts:

```yaml
apiVersion: kaniop.rs/v1beta1
kind: Kanidm
metadata:
  name: my-idm
spec:
  domain: my-idm.localhost
  replicaGroups:
    - name: default
      replicas: 1
  # Pod-level security context
  securityContext:
    runAsNonRoot: true
    runAsUser: 389
    runAsGroup: 389
    fsGroup: 389
    seccompProfile:
      type: RuntimeDefault
  # Container-level security context
  containers:
    - name: kanidm
      securityContext:
        allowPrivilegeEscalation: false
        capabilities:
          drop:
            - ALL
  # Init container security context
  initContainers:
    - name: kanidm-generate-replication-config
      securityContext:
        allowPrivilegeEscalation: false
        capabilities:
          drop:
            - ALL
```

### Key Security Settings

The configuration above applies these critical security controls:

- **runAsNonRoot: true**: Ensures containers run as non-root users
- **runAsUser/runAsGroup**: Defines the user and group IDs for all containers (UID/GID 389 recommended, matching LDAP port)
- **fsGroup**: Sets the group ID for mounted volumes
- **seccompProfile.type: RuntimeDefault**: Applies the runtime's default seccomp profile
- **allowPrivilegeEscalation: false**: Prevents processes from gaining additional privileges
- **capabilities.drop: ["ALL"]**: Drops all Linux capabilities

### Understanding the Configuration

Kaniop merges user-provided container configurations with operator-managed containers. This means:

- The `kanidm` container in the `containers` list will be merged with the operator's kanidm container
- Init containers like `kanidm-generate-replication-config` can be customized similarly
- User-defined values override operator defaults when conflicts occur

For more information on container security best practices, see the
[Kubernetes documentation](https://kubernetes.io/docs/concepts/security/pod-security-standards/#restricted).

## Customizing Appearance

You can customize Kanidm's appearance by mounting a custom CSS file. Kanidm loads CSS from
`/hpkg/override.css`, allowing you to override default styles.

### Custom CSS Example

Create a ConfigMap with your custom CSS and mount it to the Kanidm pods:

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: kanidm-custom-css
  namespace: default
data:
  override.css: |
    /* Custom styling */
    body {
      background-color: #f5f5f5;
    }
    .kanidm_header {
      background-color: #2c3e50;
      color: #ecf0f1;
    }
```

Then reference it in your Kanidm CR:

```yaml
apiVersion: kaniop.rs/v1beta1
kind: Kanidm
metadata:
  name: my-idm
spec:
  domain: idm.example.com
  replicaGroups:
    - name: default
      replicas: 1
  volumes:
    - name: custom-css
      configMap:
        name: kanidm-custom-css
  volumeMounts:
    - name: custom-css
      mountPath: /hpkg/override.css
      subPath: override.css
```

See the complete example at
[`examples/kanidm-custom-css.yaml`](https://github.com/pando85/kaniop/blob/{{KANIOP_VERSION}}/examples/kanidm-custom-css.yaml).

For more information on customizing Kanidm, see the
[Kanidm documentation](https://kanidm.github.io/kanidm/stable/customising.html).

## Management writer

Kaniop persists its initial local write-replica selection in the
`kaniop.rs/management-writer` annotation. The selected pod has a dedicated internal
ClusterIP Service, separate from the user-facing Service, that remains stable when
the latter becomes headless or when replica groups are reordered. The Service's
name incorporates the selected pod identity, so a client authenticated to a previous
writer cannot be silently redirected to a different writer.

Kaniop does not automatically move management writes when the selected writer
becomes unavailable, is removed, or becomes read-only. Identity reconciliation
remains pending rather than treating a stale replica as authoritative. Other Kanidm
replicas can continue serving applications. If a replacement writer is necessary,
quiesce all identity writers (including all Kaniop instances managing this cluster),
confirm that the replacement has caught up and that no in-flight write or credential
rotation remains uncertain, explicitly set the annotation to the replacement
write-capable pod-0 name, and resume the operator. Do not remove the annotation to
force automatic failover during an outage.

Credential agreement checks cover configured local replicas, including unavailable
ones; external replication peers cannot be checked without management HTTPS endpoint
configuration.
