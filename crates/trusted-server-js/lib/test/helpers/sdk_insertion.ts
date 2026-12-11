const nativeSetAttribute = Element.prototype.setAttribute;

type SdkTag = 'script' | 'link' | 'img';

interface InsertionOptions<Tag extends SdkTag> {
  attributes?: Record<string, string>;
  assignment?: 'property' | 'setAttribute' | 'native setAttribute';
  method?: 'appendChild' | 'insertBefore' | 'insertBefore null';
  parent?: Element;
  prepare?: (element: HTMLElementTagNameMap[Tag]) => void;
}

export function insertSdkElement<Tag extends SdkTag>(
  tag: Tag,
  url: string,
  {
    attributes = {},
    assignment = 'property',
    method = 'appendChild',
    parent = document.createElement('div'),
    prepare,
  }: InsertionOptions<Tag> = {}
): HTMLElementTagNameMap[Tag] {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) {
    element.setAttribute(name, value);
  }
  prepare?.(element);
  const attribute = tag === 'link' ? 'href' : 'src';
  if (assignment === 'native setAttribute') {
    nativeSetAttribute.call(element, attribute, url);
  } else if (assignment === 'setAttribute') {
    element.setAttribute(attribute, url);
  } else if (element instanceof HTMLLinkElement) {
    element.href = url;
  } else if (element instanceof HTMLScriptElement || element instanceof HTMLImageElement) {
    element.src = url;
  }

  if (method === 'appendChild') {
    parent.appendChild(element);
  } else if (method === 'insertBefore null') {
    parent.insertBefore(element, null);
  } else {
    const reference = parent.appendChild(document.createComment('SDK insertion reference'));
    try {
      parent.insertBefore(element, reference);
    } finally {
      reference.remove();
    }
  }
  return element;
}
