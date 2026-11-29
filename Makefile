SHELL := /bin/bash

# INSTANCE selects one deployable unit: its namespace, kustomize overlay,
# instance TOML, images and wiring all follow from it. The three units are
# structurally identical: the two mirrors (diorama-mainnet, diorama-venue) and
# the standalone bridge (diorama-cctp).
#
#   make up INSTANCE=diorama-venue
#
# Every target below that acts on a cluster takes INSTANCE, so a second
# deployment on the same host is `make up INSTANCE=<name>` with its own
# directory (see "Horizontal duplication" in the README).
INSTANCES    := diorama-mainnet diorama-venue diorama-cctp
INSTANCE     ?= diorama-mainnet
NS           := $(INSTANCE)
OVERLAY      := k8s/overlays/$(INSTANCE)
BOOTSTRAP    := k8s/bootstrap

# Machine plumbing, overridable on another box (a fresh clone boots with the
# defaults; only a differently-installed cluster needs these).
#   KUBECTL     the cluster client (pass --context/--kubeconfig through it)
#   RUNTIME     the local container runtime (podman/docker) that builds+saves
#               the images `$(CTR)` imports
#   CTR         the cluster's image importer (k3s' containerd here; a
#               non-k3s cluster overrides this - e.g. `docker` needs no import
#               and `make import` can be a no-op)
#   SUDO        how privileged commands are issued (empty for root)
#   K3S_STORAGE the node's PVC backing dir (the prune-size probe)
#
# The image *registry* is not a Makefile variable: k8s/components/registry is
# the one file that maps this repo's four images to the path a non-k3s host
# pulls from, and `make registry-push` pushes the same tags there. The storage
# *class* is the other one-file cluster fact (k8s/base/shared/storageclass.yaml,
# fanned out to every claim by k8s/components/storage). A move's copy target
# (a k3s node path) is what `K3S_STORAGE` names; the `bind-claims` target
# prints it from the cluster instead, so only the prune-size probe needs it.
KUBECTL      ?= kubectl
SUDO         ?= sudo
RUNTIME      ?= podman
CTR          ?= $(SUDO) k3s ctr
K3S_STORAGE  ?= /var/lib/rancher/k3s/storage
JQ           ?= jq
KUBECTL_NS   := $(KUBECTL) -n $(NS)
IMG_TAR      := target/diorama-img.tar
PATH         := $(HOME)/.cargo/bin:$(PATH)
export PATH

# The identity of this repo's images: the commit their sources were last
# changed in. `make build` tags each image with it and writes the tag into the
# manifest that names the image, so a rebuilt image is a changed pod template:
# `make diff` shows the drift and `make apply` rolls it. (A fixed tag rebuilt in
# place changed nothing in the template, and fixes sat in the repository for
# days without ever reaching the cluster.) The manifest edit is committed like
# any other change; it does not move the tag, which follows the sources only.
BUILD_INPUTS := Cargo.toml Cargo.lock Dockerfile crates bins config/defaults.toml
IMAGE_TAG    := $(shell git log -1 --format=%h -- $(BUILD_INPUTS) 2>/dev/null)

# The images a manifest of the selected instance pins (`localhost/…` are this
# repo's builds, one binary per image, `--build-arg BIN=<binary>`).
INSTANCE_MANIFESTS := k8s/base/$(INSTANCE) $(OVERLAY) \
  $(patsubst ../../components/%,k8s/components/%,$(shell sed -n 's|^ *- \(\.\./\.\./components/[^ ]*\).*|\1|p' $(OVERLAY)/kustomization.yaml 2>/dev/null))
ENGINE_MANIFEST    := k8s/base/$(INSTANCE)/engine.yaml
ENGINE_REF         := $(shell grep -ohE 'image: localhost/[^ ]+' $(ENGINE_MANIFEST) 2>/dev/null | head -1 | awk '{print $$2}')
ENGINE_IMAGE       := $(word 1,$(subst :, ,$(ENGINE_REF)))
ENGINE_TAG         := $(lastword $(subst :, ,$(ENGINE_REF)))
ENGINE_BIN         := $(notdir $(ENGINE_IMAGE))
# The claim binder's image (a move's `bind-claims`): the pinned alpine the anvil
# pods already import, read from the manifest so the digest has one home.
BINDER_IMAGE       := $(shell grep -rhoE 'image: docker.io/library/alpine:[^ ]+' k8s/base --include="*.yaml" | head -1 | awk '{print $$2}')
INSTANCE_IMAGES    := $(shell grep -rhoE 'image: [^ ]+' $(INSTANCE_MANIFESTS) 2>/dev/null | awk '{print $$2}' | sort -u)
LOCAL_IMAGES       := $(filter localhost/%,$(INSTANCE_IMAGES))
PINNED_IMAGES      := $(filter-out localhost/%,$(INSTANCE_IMAGES))

# The selected instance's Namespace manifest: the overlay owns it (instance
# identity, not a service template) - one rule for every unit.
NS_MANIFEST := $(OVERLAY)/namespace.yaml

.DEFAULT_GOAL := help

# The deploy chain (spec present -> images -> secrets -> snapshot -> apply) is
# order-sensitive; never let a parallel make interleave it.
.NOTPARALLEL:

# The one deployment input: the gitignored specialization. `make up` does not
# create it (its values are this deployment's facts, not boilerplate); a
# missing file is named here - with the remedy - before the kustomize build
# refuses it loudly.
spec-present:
	@if [ ! -f config/instances/$(INSTANCE)/specialization.toml ]; then \
	  echo "config/instances/$(INSTANCE)/specialization.toml is missing." >&2; \
	  echo "  copy the tracked template:" >&2; \
	  echo "    cp config/instances/$(INSTANCE)/specialization.example.toml config/instances/$(INSTANCE)/specialization.toml" >&2; \
	  echo "  then hardcode this deployment's values (endpoints, fork facts, state roots)" >&2; \
	  echo "  - the file must carry no \$${VAR} references; it is the only config source." >&2; \
	  exit 1; \
	fi

# The host harness surface: the gitignored copy of harness.example.env. It is
# not configuration (no pod reads it; the operator's loopback forwards do), so
# a fresh clone bootstraps it silently.
harness-env:
	@for f in k8s/overlays/*/harness.example.env; do \
	  d=$${f%/*}; \
	  if [ ! -f "$$d/harness.env" ]; then cp "$$f" "$$d/harness.env"; echo "created $$d/harness.env from template"; fi; \
	done

##@ Deploy (any instance)

# The one command from a fresh clone: specialization (the operator's one
# file) -> images (built + imported) -> secrets (the reth JWT) -> snapshot (a
# mirror needs chain state; the first one takes hours) -> apply. `build` runs
# `deps` itself, so the pinned third-party set is imported without a second
# pull.
#
# SKIP_SNAPSHOT=1 drops the state-source step for a stack whose chain state was
# COPIED from an earlier host (README, "Moving the stack"): `make snapshot`
# would otherwise see reth down and re-download 165 GB over the datadir that
# was just copied in. The step is the only thing `up` adds to
# `build secrets apply`.
up: spec-present build secrets $(if $(SKIP_SNAPSHOT),,snapshot-$(INSTANCE)) apply ## Build, create the JWT, source chain state (SKIP_SNAPSHOT=1 when it was copied), apply
	@echo "== $(INSTANCE) applied"
	@echo "   watch:      make status INSTANCE=$(INSTANCE)"
	@echo "   host reach: make port-forward INSTANCE=$(INSTANCE)"
	@echo "   endpoints:  make endpoints INSTANCE=$(INSTANCE)"

apply: spec-present secrets ## Apply the selected instance's stack
	$(KUBECTL) apply -k $(OVERLAY)
	@$(MAKE) --no-print-directory endpoints INSTANCE=$(INSTANCE)

diff: spec-present ## Show what `make apply` would change
	$(KUBECTL) diff -k $(OVERLAY) || true

delete: ## Delete the namespace (data survives: the StorageClass is Retain)
	$(KUBECTL) delete namespace $(NS) --ignore-not-found

##@ Move (a stack to another cluster)

# The target-side first step: the namespace and the instance's claims only (no
# workload starts), bound through a throwaway pod - with WaitForFirstConsumer a
# claim only binds when a pod consumes it, and only then does a node-local
# provisioner create the volume's path. The pod is left holding every claim so
# a pod-mediated copy (a CSI cluster: no node path to rsync into) has a writer;
# `unbind-claims` releases them before `make apply`.
#
# The printed `claim -> PV -> path` line is the copy destination: on a
# node-local provisioner it is a directory on the node, on a CSI provisioner
# the volume handle (copy through the binder pod instead).
bind-claims: spec-present ## Create + bind the instance's claims, print each claim's volume path (a move's target step)
	@$(KUBECTL) apply -f $(NS_MANIFEST) >/dev/null
	@$(KUBECTL) kustomize $(OVERLAY) \
	  | awk 'BEGIN{RS="---\n"; ORS=""} /(^|\n)kind: PersistentVolumeClaim\n/{print "---\n" $$0}' \
	  | $(KUBECTL) -n $(NS) apply -f - >/dev/null
	@claims=$$($(KUBECTL) -n $(NS) get pvc -o json | $(JQ) -c '[.items[].metadata.name]'); \
	 [ "$$claims" != "[]" ] || { echo "no claims in $(NS)" >&2; exit 1; }; \
	 $(KUBECTL) -n $(NS) delete pod claim-binder --ignore-not-found >/dev/null; \
	 $(JQ) -n --argjson c "$$claims" '
	   {apiVersion:"v1", kind:"Pod", metadata:{name:"claim-binder"},
	    spec:{restartPolicy:"Never",
	      containers:[{name:"hold", image:"$(BINDER_IMAGE)", command:["sh","-c","sleep 3600"],
	        volumeMounts:[$$c[] | {name:., mountPath:("/mnt/" + .)}]}],
	      volumes:[$$c[] | {name:., persistentVolumeClaim:{claimName:.}}]}}' \
	   | $(KUBECTL) -n $(NS) apply -f - >/dev/null
	@$(KUBECTL) -n $(NS) wait --for=jsonpath='{.status.phase}'=Bound pvc --all --timeout=300s
	@$(KUBECTL) -n $(NS) get pvc
	@echo "--- volume paths (copy destinations)"
	@for p in $$($(KUBECTL) -n $(NS) get pvc -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}'); do \
	  v=$$($(KUBECTL) -n $(NS) get pvc "$$p" -o jsonpath='{.spec.volumeName}'); \
	  path=$$($(KUBECTL) get pv "$$v" -o jsonpath='{.spec.local.path}{.spec.hostPath.path}{.spec.csi.volumeHandle}' 2>/dev/null); \
	  printf "  %-16s %-45s %s\n" "$$p" "$$v" "$${path:-<no node path: copy through the claim-binder pod>}"; \
	done

unbind-claims: ## Release the claims (delete the binder pod) before starting the stack
	@$(KUBECTL) -n $(NS) delete pod claim-binder --ignore-not-found

##@ Images (a machine cannot clone these: they are built here)

# Every image is pinned by full version tag (see k8s/base/**/*.yaml). Pre-pulling
# them into the k3s containerd store keeps pod start-up independent of registry
# DNS at deploy time (a pull at pod start once turned a deploy into ImagePullBackOff).
# They are pulled by containerd itself, by `name:tag@digest`, the exact reference
# the pods and check-pins name; an image already present is not pulled again.
# Images nothing is running are removed by kubelet's image GC whenever the image
# filesystem is above its high threshold (85%): measured 2026-11-26 at 86% disk,
# the pins and the freshly built engine were imported and then GC'd within five
# minutes, before apply. Keep the disk under the threshold before an epoch.
# Single source of truth: the manifests. LOCAL_IMAGES are the images this repo
# builds (one binary per image, `--build-arg BIN`); PINNED_IMAGES are the
# third-party references, pinned by tag *and* digest. Bumping a version means
# editing the manifest once.
deps: ## Pull the selected instance's pinned third-party images into k3s (no build)
	@for img in $(PINNED_IMAGES); do \
	  if $(CTR) images ls -q 2>/dev/null | grep -qxF "$$img"; then printf "== %s present\n" "$$img"; continue; fi; \
	  printf "== %s\n" "$$img"; \
	  $(CTR) images pull "$$img" >/dev/null || exit 1; \
	done
	@echo "third-party images in k3s: $(PINNED_IMAGES)"

# --no-cache is deliberate: a cached layer once survived a source change and
# the old binary shipped under the pinned tag (measured 2026-11-12 - two
# builds of the same tag printed one digest while crates/anvil differed). A
# deploy image must be reproducible from the tree, never "probably the tree";
# the dependency layer costs ~30 s uncached.
#
# The tag is the sources' commit (IMAGE_TAG), so uncommitted sources have no
# name to be built under and are refused, and an image already in the cluster
# store under this tag is this build (REBUILD=1 builds it again anyway).
build: ## Build + import the instance's images, tagged with their sources' commit and written into the manifests
	@[ -n "$(IMAGE_TAG)" ] || { echo "no commit touches the image sources ($(BUILD_INPUTS))" >&2; exit 1; }
	@[ -z "$$(git status --porcelain -- $(BUILD_INPUTS))" ] || { \
	  echo "the image sources have uncommitted changes; commit them first (the image tag names a commit):" >&2; \
	  git status --short -- $(BUILD_INPUTS) >&2; exit 1; }
	@for ref in $(LOCAL_IMAGES); do \
	  name=$${ref%:*}; bin=$${name##*/}; want="$$name:$(IMAGE_TAG)"; \
	  if [ ! -f "bins/$$bin/src/main.rs" ]; then \
	    printf "  %-62s manifest only (bins/%s has no source yet)\n" "$$ref" "$$bin"; continue; \
	  fi; \
	  if [ -z "$(REBUILD)" ] && $(CTR) images ls -q 2>/dev/null | grep -qxF "$$want"; then \
	    printf "== %s (already built from this commit)\n" "$$want"; \
	  else \
	    printf "== %s (build)\n" "$$want"; \
	    $(RUNTIME) build --no-cache -q -f Dockerfile --build-arg BIN=$$bin -t "$$want" . || exit 1; \
	    rm -f "$(IMG_TAR)"; \
	    $(RUNTIME) save -o "$(IMG_TAR)" "$$want" || exit 1; \
	    $(CTR) images import "$(IMG_TAR)" >/dev/null || exit 1; \
	  fi; \
	  grep -rlF "image: $$name:" k8s/base --include="*.yaml" | xargs -r sed -i "s#image: $$name:[^ ]*#image: $$want#"; \
	done
	@rm -f "$(IMG_TAR)"
	@echo "local images at $(IMAGE_TAG): $(foreach ref,$(LOCAL_IMAGES),$(firstword $(subst :, ,$(ref))))"
	@$(MAKE) --no-print-directory deps INSTANCE=$(INSTANCE)
	@$(MAKE) --no-print-directory check-pins INSTANCE=$(INSTANCE)

import: build ## Alias of `build` (kept for the documented pipeline: build + import)

# The one registry point: k8s/components/registry maps each of this repo's four
# images from its local build name (`localhost/…`, the k3s store prefix) to the
# name the cluster pulls. Nothing else names a registry or a path.
REGISTRY_COMPONENT := k8s/components/registry/kustomization.yaml

registry-push: ## Tag + push this instance's images to the registry the component names (registry hosts)
	@set -u; pushed=0; \
	for ref in $(LOCAL_IMAGES); do \
	  want=$$(awk -v old="$$ref" '\
	    /^  - name: /{n=$$3} \
	    /newName: /{ if (n != "" && index(old, n ":") == 1) print $$2 ":" substr(old, length(n) + 2); n="" }' \
	    $(REGISTRY_COMPONENT)); \
	  [ -n "$$want" ] || { echo "  $$ref: no mapping in $(REGISTRY_COMPONENT)" >&2; exit 1; }; \
	  if [ "$$ref" = "$$want" ]; then printf "  %-58s local build (no registry configured)\n" "$$ref"; continue; fi; \
	  printf "  %-58s -> %s\n" "$$ref" "$$want"; \
	  $(RUNTIME) tag "$$ref" "$$want" || exit 1; \
	  $(RUNTIME) push -q "$$want" || exit 1; \
	  pushed=1; \
	done; \
	if [ $$pushed -eq 1 ]; then echo "pushed: $(LOCAL_IMAGES)"; \
	else echo "nothing pushed: $(REGISTRY_COMPONENT) still names the local builds (the k3s import path)"; fi

check-pins: ## Verify every image reference is pinned by tag+digest and present locally
	@fail=0; \
	for ref in $(INSTANCE_IMAGES); do \
	  case "$$ref" in \
	    localhost/*) \
	      printf "  %-62s local build, tag pinned\n" "$$ref" ;; \
	    *@sha256:*) \
	      if $(CTR) images ls -q 2>/dev/null | grep -qF "$${ref%%@*}@$${ref##*@}" \
	         || $(CTR) images ls -q 2>/dev/null | grep -qF "$${ref##*@}"; then \
	        printf "  %-62s pinned + present locally\n" "$${ref%%@*}"; \
	      else \
	        printf "  %-62s PINNED BUT MISSING locally\n" "$${ref%%@*}"; fail=1; \
	      fi ;; \
	    *) \
	      printf "  %-62s NOT PINNED (no digest)\n" "$$ref"; fail=1 ;; \
	  esac; \
	done; \
	if grep -rqE 'image: [^ ]*:latest' k8s/; then echo "  'latest' tag found in k8s/"; fail=1; fi; \
	if [ $$fail -eq 0 ]; then echo "all images pinned by tag+digest and present"; \
	else echo "pin check FAILED"; exit 1; fi

deploy-engine: build apply ## Build at the sources' commit, apply (the new tag rolls the pods), wait for the engine
	@# Bound the wait by the Deployment's own progressDeadlineSeconds (the
	@# Kubernetes default is 600s when unset), not a second hardcoded timeout.
	@deadline=$$($(KUBECTL) -n $(NS) get deploy/engine -o jsonpath='{.spec.progressDeadlineSeconds}' 2>/dev/null); \
	 $(KUBECTL_NS) rollout status deploy/engine --timeout="$${deadline:-600}s"

##@ Secrets (a machine has no key: created here, never tracked)

# The only k8s-native credentials left: the reth<->lighthouse JWT (a random
# shared secret between two of this repo's own pods, useless outside the
# cluster) and the namespace itself. Every configuration value - keyed
# endpoints, the relay wallet - lives in the gitignored specialization file,
# which is mounted into the pods as a file.
secrets: ## Create the namespace + the reth JWT (idempotent; an existing JWT is never rotated)
	@$(KUBECTL) apply -f $(NS_MANIFEST) >/dev/null
	@if [ "$(INSTANCE)" = "diorama-mainnet" ]; then \
	  if $(KUBECTL) -n $(NS) get secret reth-jwt >/dev/null 2>&1; then \
	    echo "secret reth-jwt already exists in $(NS) (left untouched)"; \
	  else \
	    $(KUBECTL) -n $(NS) create secret generic reth-jwt --from-literal=jwt.hex="$$(openssl rand -hex 32)" >/dev/null; \
	    echo "created secret reth-jwt in $(NS)"; \
	  fi; \
	fi

##@ Chain state (a machine has no state: a fresh chain starts at a pin)

# A mirror's anvil re-forks from its source at the pin and needs no imported
# state (the fork materializes it). The mainnet mirror's reth and lighthouse
# do: they follow the real chain from a snapshot (reth) and a checkpoint sync
# (lighthouse), and that download is the one part of a fresh deploy measured
# in hours. The bridge needs no state at all.
snapshot-diorama-mainnet: ## Download the reth snapshot into the reth PVC (scales reth down first; skipped while reth serves)
	@if [ "$$($(KUBECTL) -n diorama-mainnet get deploy/reth -o jsonpath='{.status.readyReplicas}' 2>/dev/null)" = "1" ]; then \
	  echo "diorama-mainnet: reth is up (state already sourced; a re-download is explicit: make snapshot-force INSTANCE=diorama-mainnet)"; \
	else \
	  $(MAKE) --no-print-directory snapshot-force INSTANCE=diorama-mainnet; \
	fi

snapshot-force: ## Force the snapshot (re)download: scales reth down first
	$(KUBECTL) -n $(NS) apply -f $(NS_MANIFEST) >/dev/null 2>&1 || true
	$(KUBECTL) -n $(NS) scale deploy/reth --replicas=0 2>/dev/null || true
	$(KUBECTL) -n $(NS) delete job reth-snapshot --ignore-not-found
	$(KUBECTL) -n $(NS) apply -f $(BOOTSTRAP)/snapshot-job.yaml
	@# The wait bound is the Job's own spec.activeDeadlineSeconds, not a second
	@# hardcoded number: the manifest already owns how long the download may run.
	@deadline=$(KUBECTL) -n $(NS) get job reth-snapshot -o jsonpath='{.spec.activeDeadlineSeconds}'; \
	 test -n "$$deadline" || { echo "reth-snapshot Job declares no activeDeadlineSeconds" >&2; exit 1; }; \
	 echo "waiting for snapshot to finish (Job deadline $${deadline}s; resumable)..."; \
	 $(KUBECTL) -n $(NS) wait --for=condition=complete job/reth-snapshot --timeout="$${deadline}s" || \
		{ echo "not complete within the Job's own deadline ($${deadline}s) - check: make snapshot-status INSTANCE=$(INSTANCE)"; exit 1; }

snapshot-diorama-venue: ## No import needed: anvil-v re-forks from its source at the pin
	@echo "diorama-venue: no chain state to import (anvil-v forks from EVM_FORK_URL at the pin)"

snapshot-diorama-cctp: ## No import needed: the bridge carries cursors only
	@echo "diorama-cctp: no chain state to import (the bridge scans the live anvils)"

snapshot: ## Source the selected instance's chain state (wrapper; hours on a fresh mainnet)
	@$(MAKE) --no-print-directory snapshot-$(INSTANCE) INSTANCE=$(INSTANCE)

snapshot-status: ## Show the reth snapshot job status + progress (mainnet)
	@$(KUBECTL) -n $(NS) get job reth-snapshot 2>/dev/null || echo "no snapshot job"

# The one reset. A chain rewrite on either chain is a full reset of the
# harness: all three instances stop, every piece of the old epoch's state is
# cleared (anvil dumps, pins and boot markers; engine cursors, shadow registries
# and journals; the simulator's and the bridge's state), both anvils fork again
# at the given pins, and the run ends with assertions - it exits 0 only when
# they all hold. No prompt: the pins are the confirmation. See scripts/epoch.sh.
epoch: ## Fresh epoch on BOTH chains (DESTRUCTIVE): make epoch T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]
	@KUBECTL="$(KUBECTL)" MAKE="$(MAKE)" ./scripts/epoch.sh "$(T_PIN)" "$(V_PIN)"

##@ Host access (loopback only: the services bind ClusterIP by design)

# Exactly the forwards `harness.env` names, in the background. The anvil
# cheatcode set and /admin/* must never be a NodePort (they bind every host
# interface); a ClusterIP + a loopback forward is the only reachable shape.
port-forward: harness-env ## Open the instance's loopback port-forwards (FORWARD_* in harness.env)
	@set -a; . $(OVERLAY)/harness.env; set +a; \
	pids=""; \
	for pair in $$(env | grep -E '^FORWARD_[A-Z0-9_]+=' | sort); do \
	  var=$${pair%%=*}; spec="$${pair#*=}"; svc=$$(echo "$$var" | sed -E 's/^FORWARD_//; s/_/-/g' | tr 'A-Z' 'a-z'); \
	  echo "  $$svc: $$spec"; \
	  $(KUBECTL_NS) port-forward --address 127.0.0.1 "svc/$$svc" $$spec & pids="$$pids $$!"; \
	done; \
	trap 'kill'$$pids' 2>/dev/null' EXIT INT TERM; wait

endpoints: spec-present harness-env ## Render the consumer harness env for the selected instance (in-cluster DNS)
	@# The block `make port-forward` complements: every chain id and service
	@# name derived from the merged instance config, never repeated in a
	@# manifest. The specialization is self-sustained - every value resolves
	@# from the files alone, with no pod environment at all.
	@cargo run -q -p diorama-config -- export-env config/instances/$(INSTANCE)/instance.toml --section client

##@ Operate (any instance)

status: ## Pods, PVCs, engine status
	@$(KUBECTL_NS) get pods -o wide
	@$(KUBECTL_NS) get pvc
	@echo "--- engine status ---"
	@$(KUBECTL_NS) exec deploy/engine -- curl -sf http://localhost:8080/status | jq . 2>/dev/null || echo "(no engine in $(NS), or not ready)"

logs: ## Tail logs of all pods of the selected instance (follow)
	$(KUBECTL_NS) logs -f -l app.kubernetes.io/part-of=$(NS) --max-log-requests=10 --prefix

logs-%: ## Tail logs of one component, e.g. make logs-engine / logs-reth / logs-anvil-v
	$(KUBECTL_NS) logs -f deploy/$* --tail=100

smoke: ## End-to-end smoke test of the selected mirror (mainnet, venue)
	@case $(INSTANCE) in \
	  diorama-mainnet) ./scripts/smoke.sh --side mainnet ;; \
	  diorama-venue) ./scripts/smoke.sh --side venue ;; \
	  *) echo "$(INSTANCE) has no smoke suite (TESTING.md: one row per reason)" ;; \
	esac

##@ Forensics (read-only)

mirror-freshness: ## One view of the execution, market-data, venue and relay planes
	./scripts/mirror-freshness.sh

substrate-attest: ## Read-only substrate invariants: cursors, pins, contract code, bridge, DB, host
	./scripts/substrate-attest.sh

logs-check: ## Deep log scan: warnings/errors per component (last 30 min, normalized)
	@for c in $$($(KUBECTL_NS) get deploy -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null); do \
	  printf "== %s\n" "$$c"; \
	  $(KUBECTL) -n $(NS) logs deploy/$$c --since=30m 2>/dev/null \
	    | grep -aE "WARN|ERROR|\"level\":\"(WARN|ERROR)\"" \
	    | sed -E 's/\"timestamp\":\"[^\"]*\"/TS/; s/[0-9a-fx]{8,}/HEX/g; s/[0-9]{4,}/N/g' \
	    | sort | uniq -c | sort -rn | head -6; \
	done

##@ Scenarios (one verb for the venue, the feeds and the pool)

# A price scenario moves an asset on every plane together - the simulator's
# market, the asset's feed on each chain, the pool it is sold into - because a
# consumer refuses a scenario whose planes disagree. The simulator holds the
# market and each engine its feed as state; `price-reset` releases all of it.
# `config/scenario.toml` names the planes per asset; scripts/price.sh is the
# whole implementation and says what it cannot move (chain 1's pools).
#
# The chain-999 pools have one sender, the simulator's arbitrageur (declared in
# the same table): between scenarios it trades a pool back to the venue's price
# whenever the pool leaves its own fee band, and the scenario verb's pool step
# is a call to it. So a scenario that moves the venue is followed by the pool,
# a liquidation's sale is traded back, and a scenario that wants the pool away
# from the venue holds it (`pool-hold`, always with an expiry).
#
# MODE=market is the controlled-test posture: the venue is served without
# `controlOwned`, so the consumer reads the move as a market (it is still a
# journaled scenario; see the README's "Market mode"). `basis` moves the venue's
# perp alone and leaves the spot pair, the feeds and the pool on their sources.
price: ## Move an asset's price everywhere: make price ASSET=WHYPE PCT=-10 | PRICE=52 [STEPS=3 STEP_SECS=20] [MODE=owned|market]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh move "$(ASSET)" "$(PRICE)" "$(PCT)" "$(or $(STEPS),1)" "$(or $(STEP_SECS),20)" "$(or $(MODE),owned)"

basis: ## Move an asset's venue perp alone (basis widening): make basis ASSET=WHYPE BP=+80 [STEPS=1 STEP_SECS=20] [MODE=owned|market]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh basis "$(ASSET)" "$(BP)" "$(or $(STEPS),1)" "$(or $(STEP_SECS),20)" "$(or $(MODE),owned)"

price-reset: ## Release scenarios to their sources: make price-reset [ASSET=WHYPE] (every asset and held feed without ASSET)
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh reset "$(ASSET)"

price-status: ## Every plane's price for an asset, read-only: make price-status [ASSET=WHYPE]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh status "$(ASSET)"

feed-outage: ## Stop writing an asset's feeds so they age (price-reset resumes): make feed-outage ASSET=WHYPE
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh outage "$(ASSET)"

pool-hold: ## Keep a pool away from the venue's price for SECS (price-reset ends it): make pool-hold ASSET=WHYPE SECS=600 [PCT=-5 | PRICE=58]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh hold "$(ASSET)" "$(SECS)" "$(PRICE)" "$(PCT)"

# The selected instance's anvils (one per mirror; the bridge has none), read
# lazily: the recipes that need them query the cluster when they run, never at
# parse time (an offline `make help` must not hit the cluster).
ANVILS = $(shell $(KUBECTL_NS) get deploy -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null | grep -- '-v$$\|-t$$')

##@ Drills (a mirror's own levers)

pin-show: ## Show the resolved fork pins of the instance's anvils
	@for c in $(ANVILS); do \
		printf "%s pin: " $$c; $(KUBECTL_NS) exec deploy/$$c -- cat /state/pin 2>/dev/null || echo "(not resolved yet)"; \
	done

backfill: ## Show the CL backfill progress and the lighthouse datadir sizes (mainnet)
	@$(KUBECTL) -n $(NS) logs deploy/lighthouse --tail=200 2>/dev/null \
	  | jq -r 'select(.msg != null and (.msg|test("historical";"i"))) | "backfill: distance=\(.distance // "?") speed=\(.speed // "?") est=\(.est_time // "?")"' 2>/dev/null | tail -1
	@$(SUDO) sh -c 'du -sh $(K3S_STORAGE)/pvc-*_$(NS)_lighthouse-data/beacon/* 2>/dev/null | sort -h | tail -4'

prune-blobs: ## Reclaim backfilled blob storage (needs the CL stopped; safe for the mirror)
	@echo "scaling lighthouse down (the prune needs the database lock)..."
	$(KUBECTL) -n $(NS) scale deploy/lighthouse --replicas=0
	$(KUBECTL) -n $(NS) wait --for=delete pod -l app.kubernetes.io/name=lighthouse --timeout=180s || true
	$(KUBECTL) -n $(NS) delete job lighthouse-prune-blobs --ignore-not-found
	$(KUBECTL) -n $(NS) apply -f $(BOOTSTRAP)/prune-blobs-job.yaml
	$(KUBECTL) -n $(NS) wait --for=condition=complete job/lighthouse-prune-blobs --timeout=3600s || true
	$(KUBECTL_NS) logs job/lighthouse-prune-blobs --tail=20 || true
	$(KUBECTL) -n $(NS) delete job lighthouse-prune-blobs --ignore-not-found
	$(KUBECTL) -n $(NS) scale deploy/lighthouse --replicas=1
	$(KUBECTL) -n $(NS) rollout status deploy/lighthouse --timeout=300s
	@$(MAKE) --no-print-directory backfill INSTANCE=$(NS)

##@ Develop

test-engine: ## Run workspace unit tests on the host (cargo)
	cargo test --workspace

config-check: ## Validate every instance file through the layered loader (a live specialization, or the tracked template for a fresh clone), and the scenario table
	@for f in config/instances/*/instance.toml; do \
	  cargo run -q -p diorama-config -- check "$$f" || exit 1; \
	done
	@cargo run -q -p diorama-config -- scenario config/scenario.toml

config-lint: ## Structural gates over the tracked tree (wiring keys, templates, image pins)
	@./scripts/config-lint.sh

fitness: toolchain-check lint design-assertions config-check ast-scope config-lint ## Run the structural gates: toolchain, lint, design assertions, config check, AST scope, config lint

ci: ## Run the exact CI gates locally: workspace tests, then fitness
	cargo test --workspace --locked
	$(MAKE) fitness

toolchain-check: ## The pinned toolchain, the CI pin and Cargo's rust-version agree
	@pin=$$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml); \
	[ -n "$$pin" ] || { echo "FAIL: rust-toolchain.toml names no channel (a host would build with its own default)" >&2; exit 1; }; \
	ci=$$(sed -n 's/^ *toolchain: *\(.*\)/\1/p' .github/workflows/ci.yml | head -1); \
	[ "$$pin" = "$$ci" ] || { echo "FAIL: rust-toolchain.toml pins $$pin but CI builds with $${ci:-<no toolchain: line>}" >&2; exit 1; }; \
	msrv=$$(sed -n 's/^rust-version *= *"\(.*\)"/\1/p' Cargo.toml | head -1); \
	[ -n "$$msrv" ] || { echo "FAIL: Cargo.toml names no rust-version" >&2; exit 1; }; \
	[ "$$(echo "$$pin" | cut -d. -f1,2)" = "$$msrv" ] || { echo "FAIL: toolchain $$pin and rust-version $$msrv disagree" >&2; exit 1; }; \
	echo "toolchain ok: $$pin (Cargo rust-version $${msrv}, CI pin $$ci)"

lint: ## lint-gate: clippy, all targets, warnings are errors
	cargo clippy --workspace --all-targets -- -D warnings

design-assertions: ## Public types keep Send + Sync (rule 11)
	cargo test --workspace design_assertions

ast-scope: ## AST scope analysis: fn/struct size and nesting depth (syn, the compiler's parser)
	cargo run -q -p diorama-ast-scope -- crates bins

##@ Help

# The instance list, spelled for the usage line.
space := $(subst ,, )
INSTANCE_LIST := $(subst $(space),|,$(strip $(INSTANCES)))

help: ## Show this help
	@awk 'BEGIN {FS = ":.*##"; printf "\nUsage: make \033[36m<target>\033[0m INSTANCE={$(INSTANCE_LIST)}\n"} \
		/^[a-zA-Z0-9_-]+:.*?##/ { printf "  \033[36m%-22s\033[0m %s\n", $$1, $$2 } \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) }' $(MAKEFILE_LIST)
	@echo

.PHONY: up spec-present harness-env apply diff delete bind-claims unbind-claims deps build import registry-push check-pins deploy-engine \
	secrets snapshot snapshot-force snapshot-diorama-mainnet snapshot-diorama-venue snapshot-diorama-cctp \
	snapshot-status epoch port-forward endpoints status logs logs-check smoke \
	mirror-freshness substrate-attest pin-show backfill prune-blobs \
	price basis price-reset price-status feed-outage pool-hold \
	test-engine config-check config-lint fitness ci lint design-assertions ast-scope help
