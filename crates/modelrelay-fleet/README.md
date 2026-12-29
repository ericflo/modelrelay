# modelrelay-fleet

Virtual model orchestration for [Model Relay](https://github.com/ericflo/modelrelay).

A virtual model is a model ID with no worker behind it until a request
arrives. This crate rents a GPU from a configured cloud (RunPod, Vast.ai,
Lium, SaladCloud, Clore.ai), boots a runtime there (vLLM, SGLang, llama.cpp,
NInfer, Basalt, TensorRT-LLM, or a Dockerfile), and attaches a managed `modelrelay-worker` to the model's
channel. When demand goes away it ends the rental.

The crate is a library. `modelrelay-server` wires it to the relay core and
exposes it over HTTP; see `docs/virtual-models.md` in the repository.
