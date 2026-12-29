# The GGUF supplies every language weight. Only fetch the vision shard,
# tokenizer, configs and DFlash2 assistant from Meta's two repositories.
mr_muse_check() {
  printf '%s  %s\n' "$2" "$1" | sha256sum -c --status -
}

mr_muse_input() {
  local file="$mr_build/$1" attempt
  for attempt in 1 2; do
    mr_phase downloading "$1" "$file.part"
    mr_fetch "$2" "$file" || mr_fail "could not fetch NInfer Muse input $1 (HTTP $MR_HTTP)"
    mr_muse_check "$file" "$3" && return
    rm -f -- "$file"
  done
  mr_fail "checksum mismatch for NInfer Muse input $1"
}

mr_build="$(mr_model_dir)/build-3e1c3bce02b5"
MR_MODEL_PATH="$(mr_model_dir)/muse-3e1c3bce02b5.ninfer"
mr_pack_sha=$(cat "$MR_MODEL_PATH.sha256" 2>/dev/null)
mr_phase unpacking "checking the NInfer Muse cache"
if ! [[ "$mr_pack_sha" =~ ^[a-f0-9]{64}$ ]] || ! [ -s "$MR_MODEL_PATH" ] || ! mr_muse_check "$MR_MODEL_PATH" "$mr_pack_sha"; then
  rm -f -- "$MR_MODEL_PATH" "$MR_MODEL_PATH.sha256" "$MR_MODEL_PATH.part" "$MR_MODEL_PATH.part.conversion.json"
  # The converter stages its own output next to the destination. A killed
  # conversion can otherwise leave a second pack worth of unreachable data.
  rm -f -- "$(mr_model_dir)"/.muse-3e1c3bce02b5.ninfer.part.*.tmp
  mr_muse_input uv.tar.gz https://github.com/astral-sh/uv/releases/download/0.14.0/uv-x86_64-unknown-linux-gnu.tar.gz 5ef099434875a9c9178db4c6d058b829f9b0619aaf9258ee38dec848acc216b9
  mr_muse_input nin.tar.gz https://codeload.github.com/iamwavecut/ninfer-all/tar.gz/3e1c3bce02b592423dfd287536be1f324d9f87e2 f37a541553fd05a07672e105940f0c41d779120929eb074c6a31173ba8fe2f80
  mr_phase unpacking "installing the NInfer CPU converter"
  mkdir -p "$mr_build/src" &&
    tar -xzf "$mr_build/uv.tar.gz" -C "$mr_build" --strip-components=1 uv-x86_64-unknown-linux-gnu/uv &&
    tar -xzf "$mr_build/nin.tar.gz" -C "$mr_build/src" --strip-components=1 ||
    mr_fail "could not extract the NInfer conversion tools"
  (
    export UV_NO_CONFIG=1 UV_PYTHON_INSTALL_DIR="$mr_build/python" UV_CACHE_DIR="$mr_build/cache"
    "$mr_build/uv" venv --clear --python 3.12 "$mr_build/venv" &&
      "$mr_build/uv" pip install --python "$mr_build/venv/bin/python" --torch-backend cpu torch==2.12.1 gguf==0.19.0 safetensors==0.8.0
  ) || mr_fail "could not install the NInfer CPU converter"

  while read -r repo rev file sha; do
    mr_muse_input "inputs/$repo/$file" "https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B-$repo/resolve/$rev/$file" "$sha"
  done <<'MR_MUSE_FILES'
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 chat_template.jinja ea996e9c9830d740c1527fbd51a3dd88ef2633bbfce9a6e969b2d617af5f5be3
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 config.json 9d3946613433099a0ef754071e75d04ffec69cc844d839bd2c91602bc9fa869e
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 generation_config.json 2d4f50d0d337945659503d0f6398e624cb38b7d43f9efb61272dac9851c6cff9
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 hf_quant_config.json 40ee23b2b9371dd31100261f0e070316a8b95f3e7675224fc7716bebe1fc87d8
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 model-00005-of-00005.safetensors 331a47e37b049a1bc10e1c37bcc30ae8558046618ec048a491d5fac7f3fad32b
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 model.safetensors.index.json a2fa2095e1b2ee844f0f03075c9672191a03893433689fe7b1b77197707e309a
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 processor_config.json 784f0c92dc2a04ba1656d5b7f76be180d3d53a28eb20be83d1b11f8bee6849f8
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 qat_quantization_spec.json aac15dad631f6ffce224498f9621789baa22209c10be31049cac835bb39d32bf
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 tokenizer.json c9dbee66967b58f31a7c27f723c3760da3526ccd0427578e8905b0abb0031c4d
NVFP4 10be8b0abc62ea899ac715f7d9ad29517b203604 tokenizer_config.json 69a5398d64dd4b539c8dda2cd66a36397950241d6846acd3e24c75ef3586137f
NVFP4-assistant 29586efd3008f8df8f0c6fd573ec283e3cd85e43 config.json f9fc7c8777e92da5c9802b34b0940f57500080cb78f413ac59a867b2c6e45b53
NVFP4-assistant 29586efd3008f8df8f0c6fd573ec283e3cd85e43 hf_quant_config.json fcb7a7553b54ad019a26b22b97ec0adac44c7144d0504f1f1ff124e17acfb397
NVFP4-assistant 29586efd3008f8df8f0c6fd573ec283e3cd85e43 model.safetensors afc273ea55477d3a64e32082ad3b06f4b55004146d4f7e96e4f990eef0a07cfe
NVFP4-assistant 29586efd3008f8df8f0c6fd573ec283e3cd85e43 model.safetensors.index.json 0d7703c703be551e4c570f26189fc97e44ab3d14f13a5d4ec10f80feb0c37bc2
MR_MUSE_FILES
  mr_gguf="inputs/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf"
  mr_muse_input "$mr_gguf" "$mr_muse_url" 99ffe674d68fe1fa100f27b635cf7f75387f08a1660accad96a27609b89f412b

  mr_phase unpacking "converting Muse Glimmer with vision and DFlash2 on CPU"
  (
    cd "$mr_build/src" &&
    OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 "$mr_build/venv/bin/python" -m tools.convert \
      --recipe muse_glimmer_gguf --device cpu --model ../inputs/NVFP4 \
      --source "gguf=../$mr_gguf" --source dflash2=../inputs/NVFP4-assistant \
      --components text,vision,dflash2 --name Muse-Glimmer-1.5-30B --out "$MR_MODEL_PATH.part"
  ) || mr_fail "the NInfer Muse conversion failed"
  mr_phase unpacking "verifying the NInfer Muse pack"
  # The v4 writer generates a fresh UUID for every file set. Check the
  # stable model identity and every object digest before publishing, then
  # remember this file's own SHA-256 for reuse without the Python tools.
  (
    cd "$mr_build/src" &&
    "$mr_build/venv/bin/python" - "$MR_MODEL_PATH.part" <<'MR_VERIFY'
import hashlib
import sys
from tools.artifact.pack import Artifact, verify

with Artifact(sys.argv[1]) as pack:
    if not pack.hashes or pack.hashes[:32].hex() != "ce81192463a005fd9b16e9483c13c1b2fd296b32855ebc7ac6369964d11d27d1":
        sys.exit("Unexpected NInfer Muse model identity")
    verify(pack)
with open(sys.argv[1], "rb") as data, open(sys.argv[1] + ".sha256", "w") as output:
    print(hashlib.file_digest(data, "sha256").hexdigest(), file=output)
MR_VERIFY
  ) || mr_fail "NInfer Muse pack verification failed"
  mv -- "$MR_MODEL_PATH.part" "$MR_MODEL_PATH" &&
    mv -- "$MR_MODEL_PATH.part.sha256" "$MR_MODEL_PATH.sha256" ||
    mr_fail "could not save the verified NInfer Muse pack"
fi
rm -rf -- "$mr_build" "$MR_MODEL_PATH.part.conversion.json"
