{
  description = "xmr_fundraise_module: the XMR fundraise client as a Logos core module.";

  # The same inputs and pins as zXMR's zxmr_module (flake.lock is its).
  inputs = {
    logos-module-builder.url = "github:logos-co/logos-module-builder";
    # Dependencies: only their contracts are consumed, for the typed clients.
    monero_node_module = {
      url = "github:logos-co/logos-monero-node-module";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
    # marclawclaw's fork, under its own ID: the transaction key, received outputs and signed key
    # images (logos-co/logos-monero-wallet-core-module#25).
    phi_monero_wallet_core_module = {
      url = "github:marclawclaw/logos-monero-wallet-core-module/d3317d8beadf138665ed7d6d7623fa9da1a4ec33";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
    lez_core = {
      url = "github:logos-blockchain/logos-execution-zone-module/5abb440364b73549b4c1787f6a3affd9f654f629";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
    # monero_node_module's own dependency, which it does not publish (below).
    tor_module.follows = "monero_node_module/tor_module";
  };

  outputs = inputs@{ self, logos-module-builder, ... }:
    let
      module = logos-module-builder.lib.mkLogosModule {
        src = ./.;
        configFile = ./metadata.json;
        flakeInputs = inputs;
      };
      lib = logos-module-builder.inputs.nixpkgs.lib;
      # monero_node_module's flake publishes no `config`, so a flake that
      # bundles this module with its dependencies (Basecamp's launcher) cannot
      # see that it needs tor_module. Name it with this module's
      # dependencies, for bundling only: metadata.json lists what it calls.
      withTor = c: c // { dependencies = (c.dependencies or [ ]) ++ [ "tor_module" ]; };
    in
    module // {
      configFor = lib.mapAttrs (_: withTor) module.configFor;
    };
}
