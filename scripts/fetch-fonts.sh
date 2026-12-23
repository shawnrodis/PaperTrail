#!/usr/bin/env bash
# Fetch the bundled font pack into assets/fonts (or $1).
#
# PaperTrail embeds Liberation Sans + DejaVu Sans in the binary;
# every other family (Liberation Serif/Mono, Noto Condensed, and
# the Noto script fonts incl. CJK) ships as files in a fonts/
# folder beside the executable, because the CJK faces alone are
# ~80 MB and must not bloat the core library. They are not
# committed to git either: this script downloads them from pinned
# upstream commits, SHA-256 verified, and CI runs it before
# building and copies the result into the release. A missing font
# file at runtime is a named conversion error, never a silent
# glyph drop (see rust/src/fonts.rs).
#
# Licenses: Noto = SIL OFL 1.1 (assets/fonts/LICENSE-Noto.txt),
# Liberation = SIL OFL 1.1 (assets/fonts/LICENSE-Liberation.txt).
set -euo pipefail
DEST="${1:-assets/fonts}"
mkdir -p "$DEST"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# fetch <file> <url> <sha256>
fetch() {
  local file="$1" url="$2" want="$3"
  if [ -f "$DEST/$file" ] && [ "$(sha256_of "$DEST/$file")" = "$want" ]; then
    echo "ok (cached) $file"
    return
  fi
  echo "downloading $file"
  curl -fsSL --retry 3 --retry-all-errors --connect-timeout 20 --max-time 240 -o "$DEST/$file.tmp" "$url"
  local got
  got="$(sha256_of "$DEST/$file.tmp")"
  if [ "$got" != "$want" ]; then
    echo "SHA-256 mismatch for $file: got $got want $want" >&2
    rm -f "$DEST/$file.tmp"
    exit 1
  fi
  mv "$DEST/$file.tmp" "$DEST/$file"
}

fetch NotoEmoji-Regular.ttf \
  https://cdn.jsdelivr.net/gh/google/fonts@ba5b6e57f9ba58c967fbe54dafb5eaa12fcc77c9/ofl/notoemoji/NotoEmoji%5Bwght%5D.ttf \
  de6c18832938afc99caf132b39d6a30a19bac7f2e812e28db2535b4608d27551
fetch NotoSans-Condensed.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSans/NotoSans-Condensed.ttf \
  5c15b8bb0ac1bbd533917b23968c6f0a420f143533e1293cc575f4f9dd543be8
fetch NotoSans-CondensedBold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSans/NotoSans-CondensedBold.ttf \
  4a0ebfb80ea6875f9362d3fbb0b6d03568ff43fb60cbc6ebbbc97b2096507bae
fetch NotoSans-CondensedBoldItalic.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSans/NotoSans-CondensedBoldItalic.ttf \
  29138d47e54746bc3b6102028e72725caf496aeb4603bb95601363a9d072476d
fetch NotoSans-CondensedItalic.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSans/NotoSans-CondensedItalic.ttf \
  5a2a813f8d32bf4b13e2bda49227ee6baa3936933e6b83898abba8c19b2ad0cb
fetch NotoSansAdlam-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansAdlam/NotoSansAdlam-Bold.ttf \
  557c8e7e2266dfff9881e52a6b05d7b6eddbe8b867b78e6a2da6c8c810c992e0
fetch NotoSansAdlam-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansAdlam/NotoSansAdlam-Regular.ttf \
  bcf1e6842ae5c669dbbac6adab220662eecdcda1738dd7bea67b6f63fdf3aefe
fetch NotoSansArabic-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansArabic/NotoSansArabic-Bold.ttf \
  ed2711b387750ae991b6a980b8dd16fdd65e6702b97e9f52adf3a8edf09ef4df
fetch NotoSansArabic-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansArabic/NotoSansArabic-Regular.ttf \
  ceea25b464a656dc3b26849bab9356740401af62aedf1bfa8b7f0d9b75925b1b
fetch NotoSansArmenian-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansArmenian/NotoSansArmenian-Bold.ttf \
  4767e3e240db91f638a56c86db9b9f83b0f4e8749b11f83bb6724c85ef418149
fetch NotoSansArmenian-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansArmenian/NotoSansArmenian-Regular.ttf \
  c3332abfe298018517d7f5b687a9c0f5c92f163ea9258f23934eaa7a9378f40e
fetch NotoSansBengali-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansBengali/NotoSansBengali-Bold.ttf \
  7ad632c41ae1ac0931bfffb703470df0fd03e76bcb78f1fcd023d35fbed5ea8e
fetch NotoSansBengali-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansBengali/NotoSansBengali-Regular.ttf \
  6300c5370cd688b0641343de4c786de6d412bb6c578d129dae75e93a0322dcab
fetch NotoSansCanadianAboriginal-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansCanadianAboriginal/NotoSansCanadianAboriginal-Bold.ttf \
  81c31d913499836e04735d4798ebc27ec04861517425bc221b1e0415e0f6b1bc
fetch NotoSansCanadianAboriginal-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansCanadianAboriginal/NotoSansCanadianAboriginal-Regular.ttf \
  70735441641a0a90f9f1baa45c7340deea77f19c5829fc71162bb443acad2ca7
fetch NotoSansCherokee-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansCherokee/NotoSansCherokee-Bold.ttf \
  b296bdc657234f5e52b1f199bfe4f66557d124e6130c9e73445228808b01dd7d
fetch NotoSansCherokee-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansCherokee/NotoSansCherokee-Regular.ttf \
  b1fc4e947c0647dc79e88a6583c3b50d81d533732cd9be821d4d4999def842cd
fetch NotoSansDevanagari-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansDevanagari/NotoSansDevanagari-Bold.ttf \
  19cc835a064c4af63e3c20feb54f5bf51dc25ffa52c0f493a23904572af8b26e
fetch NotoSansDevanagari-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansDevanagari/NotoSansDevanagari-Regular.ttf \
  385e78e6359a9d88a0f243d53b1209d7548361ba2194e2b9ec779bcaa7e8949d
fetch NotoSansEthiopic-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansEthiopic/NotoSansEthiopic-Bold.ttf \
  3b059ae981d216a7ca2c2a5be77f8d6049945f61566f9855982424f17d5584db
fetch NotoSansEthiopic-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansEthiopic/NotoSansEthiopic-Regular.ttf \
  e3a81ca66eb6d6b1a50a287c1dba18195541f69e0986f8b49a42658aa592ff0d
fetch NotoSansGeorgian-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGeorgian/NotoSansGeorgian-Bold.ttf \
  0f27678704367df776f1a0f433b24ef77108253fd26e6fb775b889f6f3726eb6
fetch NotoSansGeorgian-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGeorgian/NotoSansGeorgian-Regular.ttf \
  b36ab61cbdd820ffd32f957f704f5bf0c53655e820b7a64001091058919a11a6
fetch NotoSansGujarati-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGujarati/NotoSansGujarati-Bold.ttf \
  dfa02697acd99735fab0082a0387ff7c2c9288227e80c0d277479cf29dd4cb4e
fetch NotoSansGujarati-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGujarati/NotoSansGujarati-Regular.ttf \
  8d5c22d7b729ef2839e6d1fe2cde77b2d083907be3659bca63676baa76e01fd6
fetch NotoSansGurmukhi-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGurmukhi/NotoSansGurmukhi-Bold.ttf \
  3330d107d9756f6d43091a520fcbc0105176fb970fa7e23d5e84e602c968bb75
fetch NotoSansGurmukhi-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansGurmukhi/NotoSansGurmukhi-Regular.ttf \
  bbde4d85fdfb998eff6921cb2c7a9a7924a1c95560a6aa9a06172530e4f596da
fetch NotoSansHebrew-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansHebrew/NotoSansHebrew-Bold.ttf \
  a30243d1c625eaf63bb889f036fe9de97e81d9248976f89e6e4252f9668c832e
fetch NotoSansHebrew-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansHebrew/NotoSansHebrew-Regular.ttf \
  a7fa16fffb27bedb060a0866267c29e9859aeb9c21cc33f5b3aaf6eb062eca85
fetch NotoSansKannada-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansKannada/NotoSansKannada-Bold.ttf \
  9eb680d4160918e4bf1e63183932c363d105548c05e0a5013f873ca56d781127
fetch NotoSansKannada-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansKannada/NotoSansKannada-Regular.ttf \
  5c804033c57f2c2844b1cd425f45b9a78d81d2f71bf358351b24258ebe168aea
fetch NotoSansKhmer-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansKhmer/NotoSansKhmer-Bold.ttf \
  2c622badc8c31ace01705c48924d8466f6e28c841a9bc81f276a950b4d6cf91d
fetch NotoSansKhmer-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansKhmer/NotoSansKhmer-Regular.ttf \
  5c1ec068352f1e1fe8e7a3218230360d054e104d377ef40c0423b17c34c3c259
fetch NotoSansLao-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansLao/NotoSansLao-Bold.ttf \
  b6275642ccc7f773b59f67b3240f939342d89ddadc98e0a6c3ebca2e2ce10e19
fetch NotoSansLao-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansLao/NotoSansLao-Regular.ttf \
  4a64d40850990992913d4be44b2e87a93d52f76882c1f0c0755edcb12ec57aa2
fetch NotoSansMalayalam-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansMalayalam/NotoSansMalayalam-Bold.ttf \
  bcc3ec37c2675a952fc336a5483c53f2f7e417c958b668cfeda170dc51bd998e
fetch NotoSansMalayalam-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansMalayalam/NotoSansMalayalam-Regular.ttf \
  42eb462ff13e820ebbeaaec4e7b426bd1de145d02cef8b634f5a3efd376b513c
fetch NotoSansMongolian-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansMongolian/NotoSansMongolian-Regular.ttf \
  f82ad19e5653e710e0c30a031eebac2fc9d108a0406ca8bbc458559ef26136d4
fetch NotoSansMyanmar-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansMyanmar/NotoSansMyanmar-Bold.ttf \
  0f20a5e23dfa2efd0fd98b384d8c1c6ab379810985b79e0ae4369936dec6897b
fetch NotoSansMyanmar-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansMyanmar/NotoSansMyanmar-Regular.ttf \
  9dd2bc76a822a974efce803a4b07302d14d01d5c1fa9e33a258d15a9cb513a7d
fetch NotoSansNKo-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansNKo/NotoSansNKo-Regular.ttf \
  389f4082894bf1833dc5f140a282496114366b410779fbb16b3486f4660e9313
fetch NotoSansOriya-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansOriya/NotoSansOriya-Bold.ttf \
  c0d1eb7ecdeafc860c04066d1d22f6406645a5c165c469d527762cd76b05453f
fetch NotoSansOriya-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansOriya/NotoSansOriya-Regular.ttf \
  b8d8bd784b9d09c0668233437359913c93a3a83bf37d92ecde859e2bc728a0e0
fetch NotoSansSinhala-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansSinhala/NotoSansSinhala-Bold.ttf \
  2b31c8080247f4c144db137f473bb6a2d3f7cf36d1a1a0a8bdfad2f26c15d6d4
fetch NotoSansSinhala-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansSinhala/NotoSansSinhala-Regular.ttf \
  a966549310b2d3046ba25bbeef11985428ff9356fa656fd6118bc90fb82df031
fetch NotoSansSymbols2-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansSymbols2/NotoSansSymbols2-Regular.ttf \
  630846d528dbe4c4981370a4d0a9475a1fd1491a129bb411f8e157cdb5de13c6
fetch NotoSansSyriac-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansSyriac/NotoSansSyriac-Regular.ttf \
  7e05622602dd5333006807f61b30452a94cca0a0791047a120edff00cf189082
fetch NotoSansTamil-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansTamil/NotoSansTamil-Bold.ttf \
  61ccb56bafc7f8316644b91a91ebb3a878c238238ac14cb6ea2f19fa01e9d504
fetch NotoSansTamil-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansTamil/NotoSansTamil-Regular.ttf \
  6532db33b8b264abe3a098a40619feb489b5ddf5ab1d2b46e72b51eeb548001b
fetch NotoSansTelugu-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansTelugu/NotoSansTelugu-Bold.ttf \
  e7c717097993e71944ef221f520a9d79db05e9c7652f4b037e1801c96379ca22
fetch NotoSansTelugu-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansTelugu/NotoSansTelugu-Regular.ttf \
  2c05072e8018a9be1cb0582953d9edf9a0cf129cdfb74e611de763b09c411f7f
fetch NotoSansThaana-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansThaana/NotoSansThaana-Bold.ttf \
  dfeab1e5d197dde6b81e9d5374e1a9276dcd7720c0e0479eddbfce8f5a92446a
fetch NotoSansThaana-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansThaana/NotoSansThaana-Regular.ttf \
  bb219bc7cbe681caab69bda873e38d088c723a565adb8c823d5923dade24aa63
fetch NotoSansThai-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansThai/NotoSansThai-Bold.ttf \
  2b67cfb22337a868c6c85709e648ea30c79e0a7c530a5fc169a73d3f461d7c52
fetch NotoSansThai-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansThai/NotoSansThai-Regular.ttf \
  404ddfb5ed0aaa6b6ec8a85700d682978992062d67da93903967b56cbd9a4acc
fetch NotoSansTifinagh-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSansTifinagh/NotoSansTifinagh-Regular.ttf \
  72066fbbf300dc08644b1f1a30fa25b205c9c15c82e1566d1f4aae2ebf00659c
fetch NotoSerifTibetan-Bold.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSerifTibetan/NotoSerifTibetan-Bold.ttf \
  7bc1625088a1058a0cf7f77918ab87b1a97ea685cbf46daf161d57ea740f106d
fetch NotoSerifTibetan-Regular.ttf \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSerifTibetan/NotoSerifTibetan-Regular.ttf \
  3dd3876c670008cef5e29a79392fc8874d9bb9e349fc54755b2861c050c0fd7c
fetch NotoSansCJKsc-Regular.otf \
  https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf \
  2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b
fetch NotoSansCJKsc-Bold.otf \
  https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Bold.otf \
  b5f0d1a190a7f9b43c310a8850630af12553df32c4c050543f9059732d9b4c0a
fetch NotoSerifCJKsc-Regular.otf \
  https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Serif/OTF/SimplifiedChinese/NotoSerifCJKsc-Regular.otf \
  2a2eae2628df83556c54018c41e20fa532c1b862c5256ae8b3f23feb918d12ca
fetch NotoSerifCJKsc-Bold.otf \
  https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Serif/OTF/SimplifiedChinese/NotoSerifCJKsc-Bold.otf \
  8af07d4b6c2e82bcc72a30e066eaf295f11b9424f4aad2eaa9fe0e9c3b38fc73

# Liberation Serif/Mono: upstream publishes no release assets, so
# take the Debian package (same 2.1.5 upstream) and extract just
# the Serif/Mono faces. The .deb itself is hash-pinned.
LIB_DEB_URL=https://deb.debian.org/debian/pool/main/f/fonts-liberation/fonts-liberation_2.1.5-3_all.deb
LIB_DEB_SHA256=3d5c47480067b9615f6bf9b0eda6eefcab9d837af609827015445e8e759b5b8c
need_lib=0
[ -f "$DEST/LiberationMono-Bold.ttf" ] && [ "$(sha256_of "$DEST/LiberationMono-Bold.ttf")" = "ddce09ee3483b2d5faf61f0baba8592e76e0ac6dd4ab36683e5334c288bf5eef" ] || need_lib=1
[ -f "$DEST/LiberationMono-BoldItalic.ttf" ] && [ "$(sha256_of "$DEST/LiberationMono-BoldItalic.ttf")" = "2ec6f3e5bd9b24c7fb04c229a1ee64f600e4072c03a041c96c2d62974c2ede2c" ] || need_lib=1
[ -f "$DEST/LiberationMono-Italic.ttf" ] && [ "$(sha256_of "$DEST/LiberationMono-Italic.ttf")" = "016743fc425a1b61eb349c72c02f3da6a1349d1da7a5d9aded27321397eed955" ] || need_lib=1
[ -f "$DEST/LiberationMono-Regular.ttf" ] && [ "$(sha256_of "$DEST/LiberationMono-Regular.ttf")" = "5883330d94debd992952cd8f0571b225f478c2d797d3f36c7521b0a5c9bde0f2" ] || need_lib=1
[ -f "$DEST/LiberationSerif-Bold.ttf" ] && [ "$(sha256_of "$DEST/LiberationSerif-Bold.ttf")" = "443a4dbd694b6e4689925947b456e0532e10b19c90fa32eb39ea6c2cd9db9ebd" ] || need_lib=1
[ -f "$DEST/LiberationSerif-BoldItalic.ttf" ] && [ "$(sha256_of "$DEST/LiberationSerif-BoldItalic.ttf")" = "4b2635d2ec4d992373dcae577c742a98ecfd841ffc1b8a103b5f10db163dbc7a" ] || need_lib=1
[ -f "$DEST/LiberationSerif-Italic.ttf" ] && [ "$(sha256_of "$DEST/LiberationSerif-Italic.ttf")" = "de18fe26337e03241952dca46398d5b66f3c5738d080bfd284f66e67b926f597" ] || need_lib=1
[ -f "$DEST/LiberationSerif-Regular.ttf" ] && [ "$(sha256_of "$DEST/LiberationSerif-Regular.ttf")" = "9caef765d2e891c10dd73658894f01e660fe0c1c83e0bda7d6edf561d8f623d4" ] || need_lib=1
if [ "$need_lib" = 1 ]; then
  echo "downloading Liberation Serif/Mono (Debian fonts-liberation 2.1.5-3)"
  tmp="$(mktemp -d)"
  curl -fsSL --retry 3 --retry-all-errors --connect-timeout 20 --max-time 240 -o "$tmp/fonts-liberation.deb" "$LIB_DEB_URL"
  got="$(sha256_of "$tmp/fonts-liberation.deb")"
  if [ "$got" != "$LIB_DEB_SHA256" ]; then
    echo "SHA-256 mismatch for fonts-liberation.deb: got $got" >&2
    exit 1
  fi
  # bsdtar reads .deb (ar) directly; GNU tar needs ar first;
  # python3 is the last resort (ar parse + lzma are stdlib).
  if tar -xf "$tmp/fonts-liberation.deb" -C "$tmp" 2>/dev/null; then
    :
  elif command -v ar >/dev/null 2>&1; then
    (cd "$tmp" && ar x fonts-liberation.deb)
  else
    python3 - "$tmp" <<'PYEOF'
import lzma, pathlib, sys
tmp = pathlib.Path(sys.argv[1])
data = (tmp / "fonts-liberation.deb").read_bytes()
assert data[:8] == b"!<arch>\n"
off = 8
while off + 60 <= len(data):
    hdr = data[off:off+60]
    name = hdr[0:16].decode().strip()
    size = int(hdr[48:58].decode().strip())
    if name.startswith("data.tar"):
        (tmp / name).write_bytes(data[off+60:off+60+size])
    off += 60 + size + (size % 2)
PYEOF
  fi
  tar -xJf "$tmp"/data.tar.xz -C "$tmp"
  cp "$tmp"/usr/share/fonts/truetype/liberation/LiberationSerif-*.ttf "$DEST"/
  cp "$tmp"/usr/share/fonts/truetype/liberation/LiberationMono-*.ttf "$DEST"/
  rm -rf "$tmp"
fi

# OFL license text ships with the fonts folder.
fetch LICENSE-Noto.txt \
  https://raw.githubusercontent.com/notofonts/noto-fonts/ffebf8c1ee449e544955a7e813c54f9b73848eac/LICENSE \
  0dab92d0544f7b233403f14b84a663bdbfa746982eda629e7f4f9ffe1b036feb
echo "font pack ready in $DEST"
