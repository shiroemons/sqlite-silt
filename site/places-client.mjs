import { createSiltWasmSearchClient } from "./silt-instantsearch.mjs";

export const examples = {
  airport: { query: "くうこう" },
  typo: { query: "shibyua" },
  rail: { query: "駅", hierarchicalMenu: { "area.lvl0": ["関東"] } },
  mountains: { range: { elevation_m: "1500:" }, sortBy: "places:elevation_m:desc" },
  all: {},
};

export function createPlacesClient(index, inspect) {
  const info = JSON.parse(index.infoJson());
  const bounds = JSON.parse(index.fastFieldBoundsJson());
  return {
    async search(requests) {
      // 一覧と集計が同じバッチで届く。先頭の一覧用クエリを実行時に取り出し、二重変換を避ける。
      let firstQuery;
      const client = createSiltWasmSearchClient({
        info: () => info,
        fastFieldBounds: () => bounds,
        search(query) {
          firstQuery ??= query;
          return JSON.parse(index.searchJson(JSON.stringify(query)));
        },
      }, { defaultAlias: "places" });
      const response = await client.search(requests);
      if (firstQuery) inspect(requests[0], firstQuery, response.results[0]);
      return response;
    },
  };
}
