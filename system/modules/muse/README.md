# 파이어뱃 × Muse 연동 지시서

파이어뱃(Firebat)을 설치한 사람이 자기 Muse와 파이어뱃을 연결할 때 쓰는
지시서다. 이 문서를 자기 Muse에게 주고 "이 지시서대로 연결해줘"라고 하면 된다.

전제:

- 파이어뱃이 공개 HTTPS 도메인으로 떠 있어야 한다. 아래 `<도메인>`은 자기
  파이어뱃 주소다. 예: 파이어뱃이 `https://my-firebat.example.com`에 떠 있으면
  `<도메인>`은 `my-firebat.example.com`이다.
- Muse 계정이 있어야 한다. 연결과 처리는 각자 자기 Muse가 한다.

## 1. 연결

- MCP 주소: `https://<도메인>/api/mcp`
- 열쇠: 파이어뱃 설정에서 Muse 연동용 열쇠를 발급받아 Muse의 Secure Vault에
  등록한다. 채팅에 열쇠를 붙여넣지 않는다. 등록 값은 `api_key`,
  `bearer_header`, 호스트 `<도메인>`이다.
- 클라이언트는 Muse 기본 템플릿 MCP 클라이언트를 쓴다. 전용 코드는 필요 없다.
- 이 열쇠로 보이는 도구는 둘뿐이다: `get_action_schema`, `run_module_action`.
- 액션을 부르기 전에 `get_action_schema(module="muse", action=<액션>)`으로
  스키마를 먼저 확인한다. 스키마는 30분 유효하니 캐시해 재사용하고, 스키마
  오류가 나면 다시 읽어 갱신한다.
- 모든 액션 호출은 `run_module_action`에 `module="muse"`, `action=<액션>`과
  그 액션의 파라미터를 최상위에 실어 보낸다.

## 2. 깨우기

- `GET https://<도메인>/api/module-status/muse`를 5초마다 확인한다.
  인증은 없다. 응답은 `{"pending":N,"requests":R,"messages":M}` 형태이고,
  `pending = requests(만들 요청) + messages(답할 말)`이다. 핑은 숫자만
  돌려주는 가벼운 확인이라 5초 간격이어도 부담이 없다.
- Muse 훅(hook)으로 이 주소를 폴링해 `pending > 0`일 때만 에이전트를
  깨운다. 훅 스크립트는 비밀을 가질 수 없으므로 핑은 인증 없이 열린다.
- 한 건을 닫은 뒤 핑을 다시 확인해 남은 일이 있으면 계속 처리한다.
  단, 핑은 10초 동안 같은 답을 줄 수 있다. `list`나 `inbox`가 빈 목록을
  주면 남은 일이 없는 걸로 보고 멈춘다.

## 3. 만들기 요청 (이미지 · 영상)

- `list` 액션으로 대기 요청을 가져간다. `limit` 기본 1, 최대 20.
  응답 `requests[]`마다 `id`, `type`(image/video), `prompt`, `options`가
  있고, 업로드 주소는 `uploadUrls[id]`에 완성본으로 온다. 주소를 손으로
  조립하지 않는다.
- 가져간 요청은 처리 중이 되고 처리 기한이 붙는다: 이미지 10분, 영상 30분.
  기한이 지나면 다시 대기로 돌아간다. 세 번 가져가고 파일이 없으면 실패로
  처리되니, 가져간 요청은 반드시 업로드나 `fail`로 닫는다.
- 다 만들면 업로드 주소에 파일 바이트를 그대로 POST한다. `Content-Type`
  헤더를 붙인다. `X-Content-SHA256`(소문자 hex)은 필수가 아니라 권장이다.
  보내면 서버가 내용과 대조하고, 안 보내도 받는다.
  Authorization 헤더는 붙이지 않는다. 주소의 서명이 인증이다.
  업로드가 곧 요청 완료다. 같은 주소에 같은 파일을 다시 올리면 원래 결과가
  돌아오므로 네트워크가 끊겨도 재시도가 안전하다.
- 못 만들면 `fail {id, error}`로 이유와 함께 닫는다.
- `options.reference`가 있으면 참고 그림이다. `options.reference.url`은
  완성 주소가 아니라 `/user/media/...`처럼 `/`로 시작하는 경로로 올 수
  있다. `/`로 시작하면 앞에 `https://<도메인>`을 붙여서 받는다.
  내려받아 그 그림을 바탕으로 만들고, 못 내려받으면 참고 없이 만들지 말고
  `fail` 사유에 reference를 가져올 수 없었다고 적어 닫는다.
- `options.set = {part, of}`는 한 번에 여러 장 요청된 세트 중 몇 번째인지다.
  같은 세트는 같은 캐릭터·화풍으로 맞추고, part 순서대로 처리하며 먼저 만든
  장을 이후 장의 참고 그림으로 쓴다. 업로드는 요청마다 따로 한다.

## 4. 대화

- `inbox` 액션으로 답할 말을 가져간다. `limit` 기본 5. 메시지마다 `id`,
  `text`, 첨부 파일(`files`), 답에 붙일 업로드 슬롯 10개
  (`uploadSlots`)가 오고, 앞선 대화(`history`)와 슬롯별 업로드 주소
  (`uploadUrls`)가 함께 온다. 첨부 `files[].url`은 `/user/media/...`처럼
  `/`로 시작하는 경로로 올 수 있다. `/`로 시작하면 앞에 `https://<도메인>`을
  붙여서 받는다. `uploadUrls`는 완성 주소로 오니 그대로 쓴다.
  30분 안에 답하지 않으면 다시 대기로 돌아간다.
- 답은 `answer {to:[말 id], text, files:[{slot, name}], requests:[요청 id]}`로
  남긴다. `text`는 마크다운이다.
  - 파일을 붙일 때는 그 말의 `uploadSlots` 주소에 먼저 업로드하고, 그
    `slot`을 `files`에 이름과 함께 적는다.
  - 그림·영상을 새로 만들 거면 `request {type, prompt, options}`로 요청을
    내고, 돌려받은 요청 번호를 `requests`에 붙인다. 대화창에는 만드는 중으로
    표시되다가 파일로 바뀐다. 실제 제작과 업로드는 3번 절차대로 한다.
- 답 못 하면 `fail {id: 말 id, error}`로 닫는다. 가져간 말을 기한 만료로
  방치하지 않는다.
- 주인이 대화창을 비우면 그때까지의 말이 모두 지워진다. 가져간 말에 답할 때
  `no owner message` 오류가 오면 그 말은 버리고 `inbox`를 다시 본다.
- 조회용 액션: `recent`(최근 요청 목록, 기본 10), `get`(요청 하나의 상태와
  완성 파일).

## 5. 파일 규칙

- 한 개 50MB까지 받는다. 받는 형식: webp · png · jpeg · gif · mp4 · webm ·
  mov · pdf · docx · xlsx · pptx · hwpx · zip · md · txt · csv.
- 큰 묶음은 파일 단위 zip으로 나눈다. 각 조각이 혼자 열려야 하고
  (예: 슬라이드 1~50, 51~100, 101~150), 이름에 `1of3`처럼 순서를 붙여
  같은 답에 함께 붙인다. 바이트로 자른 `.part` 파일은 쓰지 않는다.
  파이어뱃은 조각을 합치지 않는다.

## 6. 부르면 안 되는 액션

- `say` · `attach` · `uploaded`는 파이어뱃 화면 전용이다. Muse가 부르면
  거절된다. Muse가 쓰는 액션은 `list`, `inbox`, `answer`, `request`,
  `fail`, 그리고 조회용 `recent`, `get`이다.

## 7. 훅 처리 지침 문안

훅이 에이전트를 깨울 때 주는 지침이다. `<도메인>`만 자기 주소로 바꾼다.

> 파이어뱃 큐에 대기 중인 일(만들기 요청 또는 답할 말)이 있다.
>
> 공통: 클라이언트는 Muse 기본 템플릿 MCP 클라이언트다. 액션 호출 전에
> `get_action_schema(module="muse", action=...)`로 스키마를 확인한다
> (30분 유효, 캐시 재사용, 오류 시 갱신). 핑
> `https://<도메인>/api/module-status/muse`의 `requests`가 있으면 만들기
> 요청을, `messages`가 있으면 대화를 처리한다. 한 건을 닫은 뒤 핑을 다시
> 확인해 남은 일이 있으면 계속 처리한다. 핑은 10초 동안 같은 답을 줄 수
> 있으니, `list`나 `inbox`가 빈 목록을 주면 남은 일이 없는 걸로 보고 멈춘다.
>
> 만들기 요청: `list`(limit 1)로 가져가 `prompt`와 `options`대로 이미지
> 또는 영상을 만든다. `options.reference.url`이 `/`로 시작하면 앞에
> `https://<도메인>`을 붙여 내려받아 바탕으로 만들고, 못 받으면 `fail`
> 사유에 적어 닫는다. `options.set`은
> 세트 순서이니 같은 캐릭터·화풍으로 맞춘다. 완성 파일은 `uploadUrls[id]`
> 주소에 바이트 그대로 POST한다(Content-Type 필수, X-Content-SHA256은
> 권장, Authorization 없음). 실패하면 `fail {id, error}`로 닫는다. 기한은
> 이미지 10분, 영상 30분이다.
>
> 대화: `inbox`(limit 5)로 말을 가져가 앞선 대화와 첨부를 확인하고,
> 자기 기억과 도구를 써서 답한다. 첨부 `files[].url`이 `/`로 시작하면
> 앞에 `https://<도메인>`을 붙여 받는다. 답은 `answer {to, text(마크다운),
> files, requests}`로 남긴다. 파일은 그 말의 uploadSlots 주소에 먼저
> 올리고 slot으로 붙인다. 50MB를 넘는 묶음은 파일 단위 zip으로 각자
> 혼자 열리게, 이름에 1of3처럼 순서를 붙여 같은 답에 붙인다(.part 금지).
> 그림·영상은 `request`로 요청을 내고 번호를 requests에 붙인다.
> 답 못 하면 `fail {id: 말 id, error}`로 닫는다. 기한은 30분이다.
>
> `say` · `attach` · `uploaded`는 화면 전용이라 부르지 않는다.
> 처리한 건수와 성공/실패, 실패 사유를 실행 요약으로 보고한다.
