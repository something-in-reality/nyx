# `<nix/fetchurl.nix>`: a derivation that Nix builds itself by fetching a URL.
{
  url,
  name ? baseNameOf (toString url),
  system ? "",
  hash ? "",
  md5 ? "",
  sha1 ? "",
  sha256 ? "",
  sha512 ? "",
  outputHash ?
    if hash != "" then
      hash
    else if md5 != "" then
      md5
    else if sha512 != "" then
      sha512
    else if sha1 != "" then
      sha1
    else
      sha256,
  outputHashAlgo ?
    if hash != "" then
      ""
    else if md5 != "" then
      "md5"
    else if sha512 != "" then
      "sha512"
    else if sha1 != "" then
      "sha1"
    else
      "sha256",
  executable ? false,
  unpack ? false,
  impure ? false,
}:
derivation (
  {
    inherit
      name
      url
      executable
      unpack
      ;
    builder = "builtin:fetchurl";
    system = "builtin";
    urls = [ url ];
    outputHashMode = if executable || unpack then "recursive" else "flat";
    preferLocalBuild = true;
    impureEnvVars = [
      "http_proxy"
      "https_proxy"
      "ftp_proxy"
      "all_proxy"
      "no_proxy"
    ];
  }
  // (if impure then { __impure = true; } else { inherit outputHash outputHashAlgo; })
)
